# someboot 启动资源与 EFI 交接

## 1. 能力与所有权

someboot 准备启动期内存并定义交接描述。平台接手后，由 somehal 持有资源池及其同步状态。someboot 发布、接收和撤销交接记录。axloader 持有目标镜像、归档分配和交接租约，应用继续决定镜像地址、池容量和 OTA 策略。`boot-resources` 不依赖网络、文件系统或交接生产端，`efi-handoff` 组合 `efi` 与资源能力。普通 EFI 内核消费交接不需要生产端 feature。

### 1.1 资源计划

[`boot_resources`](../../platforms/someboot/src/boot_resources/mod.rs) 的 `declare_boot_resources!` 将 `ResourceRequest` 数组写入保留的 `.someboot.resources` 链接节。请求包含资源 ID、容量、对齐、地址约束和可选的 `InitialContents`，不包含应用函数或静态指针。`prepare_static_plan()` 在退出 Boot Services 前校验整个计划、申请资源并初始化内容。失败时逆序归还本轮尚未发布的申请，EFI 启动层报告错误并终止启动。没有声明时不申请应用池。原生 UEFI 加载器通过 `someboot::boot_resources::reserve()` 申请 LoaderData 页。退出固件前需要执行的镜像通过 `reserve_image()` 申请 LoaderCode 页，避免依赖固件允许执行 LoaderData。axloader 的 ELF 加载器持有目标镜像的页分配，分配在 Boot Services 仍可用时释放。

someboot 通过 `take_boot_arena()` 一次性移交 `BootResourceArena`。要使用该资源池，启动映像需启用 EFI 和 `someboot/boot-resources`。somehal 接收启动层交出的资源池，并用 `RawSpinLock` 管理分配、释放和快照。ArceOS 应用通过 `ax_hal::boot::boot_resources` 访问，未启用资源池时分配返回 `ResourceError::Unavailable`。`Allocation` 是分配的唯一所有者。资源池合计维护最多 128 个存活区间，槽位代际号防止陈旧句柄释放复用后的分配。分配从不可变前缀之后寻找不重叠的区间，容量或槽位不足时返回 `Capacity`。`snapshot()` 在同一次加锁中取得资源和存活分配记录。[somehal 资源池](../../platforms/somehal/src/boot_resources.rs) · [区间管理](../../platforms/someboot/src/boot_resources/intervals.rs)

继承目标依据自己的 `.someboot.resources` 静态计划保留资源 ID、容量和约束。没有计划时不继承应用池；请求较小容量时保留前缀容量，尾部扣除存活对象后可回收。资源容量与对象寿命分别表达：`HandoffSpec::image`、归档及 `preserve` 显式选择存活分配，旧 loader 的普通下载缓冲和已退役镜像不自动传给下一阶段。目标也是 axloader 时，仍保留它声明的等待下载容量，但祖先死亡的区间重新参与池内分配。

`InitialContents::FirmwareBootImage` 显式请求在固件仍可读文件时保存最初启动的 EFI 文件。继承阶段继续得到同一份固件来源文件，不能把它解释为当前运行子镜像。`firmware::initialize_image()` 使用固件分配的单页缓冲读文件，再复制到内核直接映射地址，避免把内核虚拟地址交给固件 DMA。文件不可访问或大于请求容量时，本次必需计划失败；不从已重定位、数据段已改变的运行镜像伪造可持久化文件。

### 1.2 构建边界

[`lib.rs`](../../platforms/someboot/src/lib.rs)、[`Cargo.toml`](../../platforms/someboot/Cargo.toml) 与 [`build.rs`](../../platforms/someboot/build.rs) 共同以 `target_os = "uefi"` 隔离内核入口、页表、SMP 及其依赖，原生构建只保留公共能力和固件适配，也不生成内核链接脚本。其他目标继续使用原有根模块和符号路径，构建脚本派生的 `cfg(efi)` 保持原语义。构建模式由 target 确定，不使用反向 feature，避免 Cargo feature 合并改变产物模式。

内核启用 `efi` 即可由固件直接启动并接收 EFI 交接。启用 `boot-resources` 后，内核还会处理自身的静态资源声明。`efi-handoff` 提供发布交接的能力，供加载器调用。内核的 `axplat-dyn → somehal → someboot` 依赖链可以独立构建，引导所需的固件适配由 someboot 提供。

## 2. EFI 交接

[#3083](https://github.com/rcore-os/tgoskits/pull/3083) 覆盖 RISC-V 从本地 ESP 到目标内核的完整启动过程。[axloader 的 ESP 入口](../../bootloader/axloader/src/loader/esp.rs) 读取并装载 `kernel.elf`，通过 [`BootExecution`](../../bootloader/axloader/src/loader/execution.rs) 进入内核。`efi-boot` 提供公共固件协议，someboot 负责接收启动参数、规划内存、退出启动服务和建立运行时映射。该路径可以在没有网络设备的 QEMU 中独立验证。

[#2802](https://github.com/rcore-os/tgoskits/pull/2802) 可基于 #3083 或包含它的 `dev` 继续适配 RISC-V 的 SNP、HTTP 网络启动、OTA 和 K3 板卡。网络接收的内核应复用同一套 ELF 装载与交接逻辑。整理分支时移除重复的内核入口、旧 `efi_stub`、FDT 保留区处理和页表规划改动。

`HandoffSpec` 描述目标镜像物理范围、cmdline、initramfs 和带 ID、版本的应用元数据。LoongArch 的 `PreparedHandoff` 在 axloader 中持有交接租约、归档和待发布记录。运行时停稳后，someboot 的 `SealedHandoff::publish()` 使用执行快照和回收凭据补齐内存图并发布记录，再由加载器进入目标 EFI 入口。调用方保留目标镜像分配。目标返回时，守卫在释放归档和租约前清除记录。LoongArch 旧路径使用退出 Boot Services 后保留的记录槽，原生 x86 UEFI 使用仍有效的固件服务发布和撤销。这两条路径各自维护其清理顺序。[交接描述](../../platforms/someboot/src/handoff/mod.rs) · [LoongArch 加载器](../../bootloader/axloader/src/axstd_loader/handoff.rs)

### 2.1 协议与继承

[`protocol::HandoffRecord`](../../platforms/someboot/src/handoff/protocol.rs) 使用 v5 和 GUID `7b9fa931-a25b-d043-b13c-63435428c473`，采用 `repr(C)`、固定宽度整数及有界数组：最多 8 个资源、128 个存活分配、128 个内存区、4095 字节 ASCII cmdline、512 字节应用元数据。它不保存 OTA 槽位或固定池。`boot_services_exited` 区分固件活动与继承阶段：前者不替代固件内存图，也不携带资源或归档；后者验证资源范围由保留的启动内存覆盖，镜像与归档分别属于显式存活分配、不覆盖不可变前缀，并验证区间、版本和边界。`caller_image` 描述旧阶段镜像，仅用于记账与验收，不授予访问权限。

LoongArch 的 [`handoff/received/loongarch64.rs`](../../platforms/someboot/src/handoff/received/loongarch64.rs) 在复用固件配置表之前，将完整记录复制到本镜像的私有存储，并负责继承资源及内存图的恢复；通用元数据副本属于 `handoff/received`，`handoff::inherited_metadata()` 不返回可被下一次生产事务改写的共享表引用。`boot_payload` 保存并交出唯一归档句柄，somehal 管理运行时领取、退役和回收记录。`arch/loongarch64/efi/mod.rs` 只转换固件表存储地址，函数指针保持原值；目标恢复内存图并跳过第二次 ExitBootServices。普通 EFI 消费端始终随 `cfg(efi)` 编译，资源恢复仅要求 `boot-resources`，与生产端 `efi-handoff` 独立。

新增的显示描述只在退出启动服务后使用。全零表示无可继承输出，非空时必须校验像素布局和完整区间的 RESERVED 或 MMIO 归属，详见[早期显示](early-display.md)。

v5 与旧记录不兼容，沿用 v3 GUID，通过版本和结构大小拒绝旧记录。LoongArch 遇到旧 GUID 明确拒绝；生产者、目标和 A/B 槽必须在本次迁移中一起重建，不承诺旧二进制槽与新协议互相交接。持久 `State` 记录格式不变，但不能靠回滚至旧协议 loader 绕过这个重建要求。

### 2.2 固件路径

EFI 入口验证配置表记录一次，再按实际启动来源决定从哪里取得参数和资源。标准固件路径由目标内核完成 `ExitBootServices`，LoongArch 旧式交接恢复已退出服务的调用方留存的资源。两条路径最后都进入 somehal 的主核初始化。[启动来源识别](../../platforms/someboot/src/handoff/source.rs)

| 启动来源 | 参数、归档与资源 | `ExitBootServices` 归属 |
| --- | --- | --- |
| 固件直接进入内核 | 从 LoadOptions 和 ESP 读启动参数，从 LoadFile2 或 ESP 读归档，按内核声明准备资源 | 目标内核 |
| 标准 pre-EBS 交接 | 沿用固件路径，合法配置表记录另供应用元数据 | 目标内核 |
| LoongArch legacy post-EBS 交接 | 校验记录与执行镜像后，从本地快照恢复参数、归档与内存图 | 最初由固件启动的内核 |

原生 EFI 加载器把独占租约与目标镜像交给 `PreparedHandoff`。目标返回或发布中途失败时，统一撤销 LoadOptions、配置表和 initrd provider。恢复全部发布状态后才释放租约。无法恢复时保留仍可能被固件引用的分配和租约，调用方收到 `RollbackFailed` 后复位。退出服务通知阻止返回路径继续调用 Boot Services。[原生 UEFI 交接](../../platforms/someboot/src/handoff/firmware/mod.rs)

LoongArch 的 someboot 在首次退出 Boot Services 前安装交接记录槽，并负责内存图投影、记录发布和 EFI 调用。旧加载器从 somehal 取得运行时资源和存活分配快照，准备归档与记录，在设备停稳后交给 someboot 发布。归档消费后，可以把资源池内区间退役，或把独占完整页交给普通分配器。[LoongArch 平台交接](../../platforms/someboot/src/arch/loongarch64/efi/handoff.rs) · [旧加载器事务](../../bootloader/axloader/src/axstd_loader/handoff.rs)

`BootCell::update()` 只在主核独占状态时使用。更新期间不得保留共享借用，也不得从异常或诊断路径重入同一个状态。早期数据由主核在没有 Rust 堆分配的情况下构造，读者依靠各自的启动发布顺序读取。[启动状态容器](../../platforms/someboot/src/boot_cell.rs)

| 状态 | 写入阶段与首次读取 | 借用和发布依据 |
| --- | --- | --- |
| `BOOT_CONSOLE` | 主核绑定早期串口，平台初始化时接收串口并发布打印回调 | `BootLocalWord` 封装单条普通机器字访存。接管完成前，守卫拒绝诊断重入。次核在架构启动发布后读取运行时回调。[串口接管](../../platforms/someboot/src/console/mod.rs) |
| `CMDLINE` | 主核在固件准备和设备树解析时复制参数，随后打印和传给内核 | 读取已保存的字节，在 `__someboot_main` 和次核启动前冻结。[启动参数](../../platforms/someboot/src/cmdline.rs) |
| `BOOT_ENTROPY` | `prepare_primary` 一次性保存已读出的 EFI RNG 或 FDT seed，运行时读取种子副本 | 协议守卫在读出 seed 后即释放。主核在打开最终分页和启动次核前完成写入。[启动熵](../../platforms/someboot/src/entropy.rs) |
| `BOOT_TABLE` | 主核完成启动页表后保存根，RISC-V 在分页前读取该值，分页后读本核 `satp` | 各架构按既有屏障和次核启动记录发布页表地址。[启动页表](../../platforms/someboot/src/mem/mmu.rs) |
| `MEMORY_MAP` | 主核登记固件与保留页，启动分配与内存接管期间仍可更新 | 更新前收回旧借用。全表在主核完成接管后冻结，次核再读取。[启动内存](../../platforms/someboot/src/mem/mod.rs) |
| RISC-V `TIMEBASE_FREQ` | 主核建立最终 FDT 后、打开分页前读取时钟频率 | 计时器读取已冻结的频率，架构启动顺序先于次核读访问。[RISC-V 入口](../../platforms/someboot/src/arch/riscv/riscv64/entry.rs) |
| `EFI_RUNTIME_TABLE` | Boot Services 退出并确定运行时地址后发布系统表。LoongArch 继承路径复用已验证地址 | `FirmwareBootContext` 消费前关闭所有借出的协议，之后只发布保留表地址。somehal 在主核最终映射中登记运行时表。[运行时系统表](../../platforms/someboot/src/source/efi/runtime.rs) |
| `PENDING`、`PUBLISHED`、`OWNED`、`CLAIMED` | 主核先登记 EFI 归档，再完成页保留并发布描述。主核在平台初始化时领取一次 | 查询返回值副本。唯一归档句柄移入 somehal，字节借用随句柄结束。归档消费和回收状态由 somehal 同步。[初始归档](../../platforms/someboot/src/boot_payload/mod.rs) |
| `BOOT_ARENA` | 主核先准备资源和初始内容，再写入资源池。EFI 启动阶段可查询快照，平台初始化时移走整个池 | 固件调用发生在资源池写入之前。查询复制记录，移交取得池的所有权。资源池恢复先在临时值中校验完整布局。[资源池](../../platforms/someboot/src/boot_resources/allocation.rs) |
| `RESERVED_CPU_AREAS`、`CPU_AREA_RUNTIME_COUNT` | 主核早期预留逐核区。somehal 构造逐核数据后，主核再发布可用数量 | 启动接口返回副本；补齐页表根后清理对应记录的缓存。架构唤醒前清理内核映像缓存，并按各架构的启动顺序发布给次核。[逐核记录](../../platforms/someboot/src/smp/mod.rs) · [次核唤醒](../../platforms/someboot/src/power.rs) |
| `STORAGE`、`SNAPSHOT`、`INHERITED_TABLE`、`CONTEXT`、`RECLAIMED` | 主核先校验 EFI 记录并保存副本，再准备发送端上下文。接收内核完成内存接管后发布回收报告 | 本镜像的快照和元数据写完后只读。旧配置表地址只在启用发送端时保存，用于下次发布，运行时借用指向本地副本。[EFI 接收端](../../platforms/someboot/src/handoff/received/loongarch64.rs) · [发布上下文](../../platforms/someboot/src/arch/loongarch64/efi/handoff.rs) |
| AArch64 `METHOD` | 主核在分页开启后解析 PSCI conduit。异常关机可以读取默认值或已发布值 | 写入期间暂时屏蔽可能重入的本地异常，写完恢复原 DAIF。正常次核唤醒只读取已发布值。[PSCI 选择](../../platforms/someboot/src/arch/aarch64/power.rs) |

### 2.3 应用策略

`axstd_loader` 显式声明 4 项资源，包括固定在 `0x200000` 的 32 MiB 镜像区、256 MiB 归档区、32 MiB EFI 槽执行区和 32 MiB 固件原文件区。`image` 持有目标镜像分配，`handoff` 持有交接事务，`ota` 持有 FAT 槽文件、状态提交和继承代次。原文件区用于初次验证、刷新并读回 `A.EFI`，因此未确认 trial 复位后能重新执行稳定槽。最初 loader 必须由可读的 EFI 文件系统启动，文件大小受声明容量限制。继承槽必须已有有效持久状态。[装载和资源计划](../../bootloader/axloader/src/axstd_loader/mod.rs) · [OTA 状态](../../bootloader/axloader/src/axstd_loader/ota.rs)

[`ota/handoff.rs`](../../bootloader/axloader/src/ota/handoff.rs) 编解码 axloader 自己的元数据 ID、版本、槽位和持久代次；someboot 只承载有界字节。固定镜像地址属于应用策略：若当前镜像已经占有相同执行区，则拒绝再次覆盖该区，不猜测 load bias。原生 x86 ELF 路径继续使用共同的 `HandoffSpec`。axloader 持有目标镜像的固件页和 someboot 返回的 `PreparedHandoff`，固件决定实际页申请与 EFI 生命周期。

axloader 的 [`http_control`](../../bootloader/axloader/src/http_control.rs) 统一路由分类、单值控制头、epoch 和 trial 准入；状态查询不要求 epoch，修改请求仍核对当前代次。两前端仅保留传输与平台动作。共同 [`elf::ElfImage`](../../bootloader/axloader/src/elf.rs) 校验 ELF64、machine、段范围及可执行入口；x86 保留未对齐段与固件 load bias，LoongArch 后端拥有页对齐、固定地址和缓存策略。someboot 的 `handoff::cmdline` 同时约束生产与消费，4095 字节 ASCII 上限不再各自实现。

### 2.4 运行时退出

LoongArch 的目标会重用继承内存图中的空闲页；关闭 HTTP socket 不能证明旧网络设备已停止 DMA。退出由 [`ax-runtime::handoff::enter`](../../os/arceos/modules/axruntime/src/handoff.rs) 编排，someboot 不依赖网络、文件系统或任务：应用完成 OTA 状态提交、释放连接并准备好交接事务后，调用终结性的运行时交接入口。当前入口只接受一个运行处理器且不支持用户地址空间交接，应用必须先停止自己创建的任务及 I/O；多处理器退出不在本阶段能力内。

退出顺序为文件系统同步与封存、块控制器停止及 IRQ 同步、网络协议任务退出并 join、网络 IRQ 同步及队列任务停止并 join、控制台排空和串口屏蔽，最后关闭本核 IRQ、抢占与 clockevent，再调用目标。块设备复用 `release_block_irqs_for_passthrough()` 已有的完整停稳契约。网络需要把 IRQ 同步、任务 join 与 DMA 停稳结果逐层返回；任何隔离保留只能保护当前内核，不能作为交接成功的证据。VirtIO 网络写入设备状态零后读取状态零，按 VirtIO 1.2 §2.4 确认设备不再访问旧队列，才允许释放队列 backing。

不采用只丢弃 socket 或禁用 CPU IRQ 的方案，因为设备仍可能异步写旧内存。也不在继承内存图中永久保留全部运行时堆来掩盖设备未退出的问题。退出一旦开始不恢复 HTTP 服务；任一步失败、处理器数量不符或目标返回都复位机器，由已经持久化的 OTA 状态处理回滚，不能返回已经停运的运行时。目标入口、地址转换和缓存维护继续归 someboot 平台适配层。

目标在开启中断、接管异常或复用祖先运行时内存前，先安装自己的异常入口、处理器局部状态和栈。返回式 EFI 程序必须保持调用方的栈、MMU 映射、处理器局部状态和中断屏蔽；已经替换这些执行上下文的内核不得返回旧 EFI 调用帧。LoongArch smoke 上传仅执行 `ori $a0, $zero, 0; ret` 的独立 ELF，要求入口返回后机器复位，重新提供具有新 epoch 的 HTTP 服务，并保持稳定 OTA 状态；它与正常内核交接分别验证返回和不返回两条路径。

## 3. 迁移与验证

所有生产端与消费端在同一 PR 重建，不保留 `efi-loader` 或旧 `loader_*` 别名。公共算法使用宿主测试验证，目标地址转换、缓存和固件生命周期通过真实 EFI QEMU 验证。

### 3.1 共同性与差异

共同机制按资源与事务分层；涉及固件调用和处理器状态的动作留在选定的平台模块，不增加公共 trait 或动态分派。

| 层次 | 共同机制 | 平台保留职责 |
| --- | --- | --- |
| 资源 | 请求校验、所有权、失败回退、快照 | EFI 页申请、直接映射 |
| 交接 | 描述校验、ABI、应用元数据、事务 | 配置表与 LoadOptions/LoadFile2 |
| 启动 | 校验目标及活动镜像不重叠 | EFI ABI、缓存、继承内存图 |

只重命名旧 feature 无法移走固定三池和 OTA 字段；新增独立软件包则会拆散 someboot 已有的启动资源生命周期，因此采用现有软件包内的公共模块。所有功能转发已在 axstd、ax-runtime、ax-hal、axplat-dyn、somehal 和 axloader 同步迁移，删除旧入口而不建立兼容别名。

### 3.2 固件上下文与内核映射

`efi-boot::FirmwareBootContext` 持有引导固件上下文。调用方借用 `FirmwareTables` 获取配置表以及需要保留的存储区间。退出成功后移交 `FirmwareRuntimeContext`。首次退出尝试前的失败返回原引导上下文供调用方回滚，退出尝试后的失败仅携带运行时上下文。运行时地址转换使用最终 EFI 图，并按 `EFI_MEMORY_RUNTIME` 筛选条目，保留固件描述符的步长、版本和扩展字节。

`source::efi` 共享 EFI 描述符分类、重试和候选清单。直接启动、原生 EFI 和继承交接都调用 `entry::plan_primary_memory()`，在 `execute_primary()` 中应用已选资源。原生 EFI 重新取得内存图时重置固定候选清单，只有对应 key 成功退出 Boot Services 后才发布。原始描述符保存在 128 KiB 的 EFI 缓冲区，虚拟地址转换时原地压缩，保留固件的步长、版本与扩展字节。候选清单和正式清单分别有 520 条容量，预检最多使用 512 条，并为 UART、DTB、逐核区和实际占用的页表预留拆分空间。FDT 规范化仍使用一张临时清单。引导主核的默认链接栈为 256 KiB。

EFI 预检从 `GetMemoryMap()` 选择缓存策略，并从 Memory Attributes Table（MAT）取得运行时内存的逐页 RO、XP 权限。无 MAT 条目覆盖的运行时 RAM 使用可读、可写、可执行的兼容映射。各架构的预检和建表共用映射请求生成器。`page-table-generic` 从生产映射几何计算页表页上界。`BootMapView` 暂存 UART 区间编辑。`BootAllocations` 固定 DTB 副本、逐核区域和页表区的地址。建表结束后再登记实际占用的页表页。`MemoryMapping` 将资源所有权与缓存、访问权限和 `no-map` 分开，通过 `MemIf` 的统一清单交给平台及运行时页表。清单也记录原始内存描述符之间空洞中的 `no-map` 区间，平台补入固定区间时保留这些排除区。LoongArch 的硬件 DMW 绕过页表，逐页权限和排除区只约束软件映射与分配。

### 3.3 验收边界

#### RISC-V 本地 ELF 交接

EDK II 加载 `BOOTRISCV64.EFI`。axloader 用 PC 相对寻址执行自身重定位，再打开同一 ESP 上的 `EFI/BOOT/kernel.elf`。直接让固件装载包装过的内核会跳过 ELF 校验、重新选址和交接撤销，无法验证真实加载器。此路径复用原生加载器的解析、分配和租约，不要求固件提供网络协议，也不引入 OTA 状态。

介质必须可信。ELF 校验只约束装载布局、入口及相对重定位。加载器从符号表确定 `efi_pe_entry`，按 `PT_LOAD` 复制并清零未初始化区域，执行 `fence.i`。读取期间同时占用原文件和目标镜像的空间，交接前关闭文件并释放文件副本。目标页由 `BootExecution` 持有。someboot 使用原固件句柄读取可选命令行和归档，自行决定能否退出服务。内核返回时先撤销发布、归还页，再传回原 EFI 状态。撤销失败时冷复位。成功退出后由内核管理资源。

`cargo xtask axloader test qemu --target riscv64-unknown-uefi` 检查平坦内核的命令行和归档、高地址内核的非零装载偏移与 `GetTime`，以及内核对启动栈重定位的拒绝。测试使用固件提供的设备树。部署前可保留原启动介质，回退时恢复原 EFI 启动文件。该路径不改变 x86_64、LoongArch64 的 A/B 启动选择。

#### 现有平台验证

someboot 宿主 profile `boot-resources` 验证计划校验、部分申请回退、存活区间、退役与协议拒绝；原生 UEFI 产物契约检查实际 rlib、依赖与构建脚本输出，确认没有内核入口。Clippy 配置覆盖 x86 裸机、原生 x86 UEFI、AArch64 EFI 编译、RISC-V 非 EFI、LoongArch 普通 EFI、资源及交接生产组合。

`python3 bootloader/axloader/scripts/loong-qemu-smoke.py` 先执行脱离网络、OTA 和交接生产端的资源应用，再在独占 FAT、QMP socket 和宿主端口中验证写满返回 `409 ota_storage_failed` 且状态不变，以及 HTTP 独立 ELF、cmdline/initramfs、未确认 trial 复位回滚、旧确认拒绝、新 trial 确认及再次复位后的稳定摘要。x86 使用 `cargo xtask axloader test qemu --target x86_64-unknown-uefi` 的既有可选 payload 和真实 FAT OTA 回归。宿主模型不能代替这些固件和持久存储证据。AArch64 EFI 镜像生成与 LoongArch 非 EFI 启动不在本轮范围。


## 4. 启动内存回收

本能力采用接收方完成接管后再回收的生命周期。参考 [UEFI 2.11 §7.2](https://uefi.org/specs/UEFI/2.11/07_Services_Boot_Services.html)、[Limine memory map](https://github.com/limine-bootloader/limine-protocol/blob/trunk/PROTOCOL.md#memory-map-feature) 和 [Multiboot2 memory map](https://www.gnu.org/software/grub/manual/multiboot2/html_node/Boot-information-format.html)，物理 RAM 的可用性与当前对象占用分别表达。仅把 loader 代码结束等同于可回收会破坏仍在使用的栈、页表及 CPU-local，因此回收发生在目标内核。

### 4.1 内存分类

[`MemoryType`](../../components/kernutil/src/memory.rs) 明确区分固件保留、当前启动分配和等待接管的旧分配。`BootData` 用于 early RAM、资源及载荷，`BootReclaimable` 用于上一阶段仍被执行上下文引用的内存。`Reserved` 继续表示固件或无法证明可回收的区域；Runtime Services、系统表、配置表数组、各配置表载荷所处的固件描述符、ACPI 与 MMIO 均保持保护。共享交接记录本身仍在 EFI Runtime Services 内存里，复制记录不意味着可以释放原表。

[`received::loongarch64::receiver_map`](../../platforms/someboot/src/handoff/received/loongarch64.rs) 将旧 `KImage`、`PerCpuData` 和 `BootData` 转成待回收，再扣除目标静态计划、当前镜像、未消费归档及显式存活对象。所有裁剪通过 [`BootMap::assign`](../../platforms/someboot/src/handoff/memory.rs) 构建候选 map；覆盖固件区、区间缺口或超过 128 段时失败，原 map 不变。目标自身 early allocator 只取 `Free`，不能提前使用待回收范围。

### 4.2 不可返回的接管

[`ax-runtime::handoff::enter`](../../os/arceos/modules/axruntime/src/handoff.rs) 负责文件系统、IRQ、任务与 DMA 的停稳，随后在 IRQ 和抢占关闭的无分配窗口中形成 `ExecutionSnapshot`。[`page-table-generic::visit_table_frames`](../../memory/page-table-generic/src/table.rs) 只读遍历根表完整跨度及中间表帧，不包括叶数据页；[`ax-mm`](../../os/arceos/modules/axmm/src/lib.rs) 持有活动地址空间锁并核对硬件根表。栈与 TLS 由资源所有者报告真实 backing，虚拟栈逐物理页报告，bootstrap 栈使用平台提供的边界。

交接时必须先保护旧执行环境，再让目标建立自己的环境。准备阶段仍允许分配和失败回退；设备退出后不再恢复旧运行时，封存失败或目标返回都复位。

```mermaid
sequenceDiagram
    participant A as axloader
    participant R as ax-runtime
    participant B as someboot
    participant T as target
    A->>A: prepare image/archive/preserve
    A->>R: enter
    R->>R: stop I/O, tasks, DMA, IRQ
    R->>A: execution snapshot
    A->>B: project memory map (no allocation)
    A->>A: publish v5 record
    A->>B: enter EFI image
    B->>T: EFI entry with v5 record
    T->>T: copy record, own tables/vectors/stack
    T->>T: bind own CPU-local
    T->>B: complete_boot_takeover
    B->>B: BootReclaimable to Free
    T->>T: freeze platform lists, initialize allocator
```

[`axplat-dyn::boot::main`](../../platforms/axplat-dyn/src/boot.rs) 在主 CPU 绑定成功后、`call_main` 前调用完成入口。此时 someboot 已安装本镜像的页表、异常入口和栈，`bind_current_cpu` 又替换了 CPU-local。此后旧代码、栈与表页才成为普通 RAM；返回旧 EFI 调用帧已不合法。原生 x86 UEFI 仍遵循活动固件与返回式调用的生命周期，不执行这条后 EBS 回收路径。

### 4.3 后期归还与验证

[`boot_payload::Initramfs`](../../platforms/someboot/src/boot_payload/mod.rs) 是不可复制的归档句柄，`bytes()` 的借用受其寿命约束。主核入口把句柄移交给 [somehal 的归档模块](../../platforms/somehal/src/host_initramfs.rs)。解包及符号表复制完成后，`finish(self)` 消耗句柄。设备树只提供字节范围，只有原先空闲且完全落在归档内的整页可以归还；已有保留区和不完整的边界页保持保留。

对继承的归档，`BootResourceArena::transferable_tail()` 在不释放原分配记录的前提下，找出超出接收方保留容量的尾页。归档页移交明确区分待移交与三种终态：待移交只由唯一的 `InitramfsReclaim` 凭证表示，凭证尚未提交时不算已移交且 `reclaimed_initramfs()` 返回 `None`。分配器返回非零管理量后，`complete(self, managed)` 一次性消费凭证，退役原资源池分配成功才记录 `Transferred` 回执（包含区间与管理量）并令 `reclaimed_initramfs()` 返回该区间；退役时发现先前已验证的原分配记录缺失属于不可恢复的内部不变量失败，`complete()` 返回错误且不记录终态或成功回执，调用方不得继续并留下双重归属。整段分配都在接收方保留容量内时，`archive_tail()` 返回 `Ok(None)`，`from_pages()` 退役原资源池分配并记录 `ReturnedToPool` 终态，`reclaimed_initramfs()` 保持 `None`；`archive_tail()` 或该退役操作发现记录缺失同样按内部不变量失败中止，不记录 `Retained`。分配器返回 `Ok(None)` 或错误时，`retain(self)` 一次性消费凭证并记录 `Retained`，原资源池分配保持存活且不退役；丢弃未提交凭证同样记录 `Retained`，类型上的 `#[must_use]` 提示调用方显式提交或保留。

该启动路径 `release_archive_pages()` 只尝试一次，拒收后本阶段不再重试，也不从存活资源池记录重建待移交凭证。保留原资源池记录用于追踪当前阶段尚未转移的归属、阻止区间被复用，并在后续作为存活分配进入下一次交接；它不是本阶段的重试凭证。分配器拒绝或空间不足以容纳元数据时，日志给出 `host initramfs pages retained` 的具体原因；若已验证的继承分配记录在资源池中缺失，则属于不可恢复的内部不变量失败并中止启动。

平台启动内存列表完成后保持不可变。`plan_archive()` 标记的 `ReclaimableInitramfs` 页在 LoongArch 交接记录中编码为 `BOOT_DATA`。axloader 把归还凭据中的完整物理区间交给 `project_memory_map()`，由 `BootMap` 检查原归档范围和 `BOOT_DATA` 归属，再将已归还的页标为 `FREE`。凭据另记扣除元数据和对齐填充后的分配器管理量。该数值只证明分配器接纳了容量，不能代替重新分配和读写验证。

现有 LoongArch smoke 从运行时 `axloader_memory` 记录取得两级 loader 的 EFI 实际镜像范围，以最后一次冷启动记录划分生命周期，不依赖早期内存图打印。它临时生成 1 MiB 归档夹具，独立 helloworld 目标使用普通 `alloc_pages` 从回收的旧镜像、资源池和消费完成的归档中取得页面，写满一页并读回，输出 `HANDOFF_MEMORY_RECLAIM_PASSED` 与 `HANDOFF_INITRAMFS_RECLAIM_PASSED`。组件验证覆盖任意顺序释放、容量失败、代际拒绝、版本拒绝、页边界与区间裁剪；页表验证包含四帧根表和巨大叶映射。A/B 文件与目标必须一起重建至 v5，持久 OTA 状态格式不变。

验证边界需要分开记录：somehal 宿主测试使用真实 `BootResourceArena` 夹具验证整段归还资源池（`ReturnedToPool`）、普通分配器接纳后的退役与回执（`Transferred`）、拒收后保持存活（`Retained`）以及已验证记录缺失时不发布终态，但不证明真实硬件或固件交接；隔离的 buddy-slab 分配器测试只证明 `add_compact_region` 接纳区间后能重新分配和复用，不证明真实启动交接；QEMU axloader 交接用例证明该虚拟平台上的真实接管、资源池与归档回收及页面写读路径；EFI 固件路径目前尚未通过，隔离分配器结果和 QEMU 交接结果都不能标为 EFI 固件验证。

### 4.4 交接前后的内存分布

LoongArch 在线 axloader 持有完整资源容量，实际对象只占其中一部分。[`receiver_map`](../../platforms/someboot/src/handoff/received/loongarch64.rs) 根据接收方的计划和存活对象重新划分用途；同一模块的 `complete_takeover()` 完成后才允许普通分配器使用旧阶段的页面。图按用途分组，不按地址比例绘制；只有 IMAGE 起点 `0x200000` 固定，其他物理地址由本次固件分配决定。

```mermaid
flowchart LR
    subgraph L[axloader 已准备目标]
        direction TB
        LI["IMAGE 32 MiB<br/>0x200000 起：目标镜像及空闲容量"]
        LA["ARCHIVE 256 MiB<br/>待消费 initramfs 及空闲容量"]
        LS["SLOT 32 MiB + FIRMWARE 32 MiB<br/>OTA loader 镜像、固件原文件及剩余容量"]
        LE["旧执行环境<br/>代码、栈、页表、TLS、CPU-local"]
        LF["固件保留、Runtime、ACPI、MMIO<br/>系统表、仍可达配置表和共享交接记录"]
    end
    subgraph T[普通目标完成接管]
        direction TB
        TI["目标自身镜像：KImage<br/>当前栈、表页、CPU-local：保持占用"]
        TA["未消费 initramfs：BootData<br/>解包借用结束前保持占用"]
        TF["合格完整页：Free<br/>资源剩余容量及旧上下文进入普通分配器"]
        TP["固件与共享表：继续保留"]
    end
    LI --> TI
    LI --> TF
    LA --> TA
    LA --> TF
    LS --> TF
    LE -->|接管完成后| TF
    LF --> TP
    TA -->|finish 后实际插入分配器| R["后期归还归档页<br/>扣除 allocator 元数据"]
```

旧固件 loader 的镜像可以在 loader → OTA loader 时先转成普通 RAM；OTA loader 的镜像位于保留的 SLOT 容量内，要等普通目标不再声明这个池时才转成普通 RAM。两者可能处于不同回收阶段，因此 `reclaimed::exercise()` 同时核对最新交接报告和宿主从日志取得的两级镜像范围。测试在每个要求范围内实际取得至少一个完整普通页、写满并读回，不宣称逐页覆写了整个容量。

原生 x86 UEFI 的 axloader 保留仍可能返回的调用帧和缓冲区，接收内核自己执行 ExitBootServices。随后 `source::efi::memmap` 把符合条件的 Loader 和 Boot Services 描述符转成 `Free`，再排除目标、归档和固件仍引用的存储。[原生 UEFI 交接](../../platforms/someboot/src/handoff/firmware/mod.rs) · [EFI 内存图](../../platforms/someboot/src/source/efi/memmap/mod.rs)

```mermaid
flowchart LR
    X["x86 axloader<br/>EFI 镜像、下载缓冲和固件栈仍有所有者"]
    X --> E["目标 EFI 入口<br/>Boot Services 仍有效"]
    E -->|目标返回，服务仍有效| C["撤销协议、恢复参数<br/>由 EFI 释放本事务分配"]
    E -->|内核执行 ExitBootServices| M["复制最终固件内存图<br/>保护目标、归档、固件表及 Runtime"]
    M --> F["符合条件的 Loader/Boot Services 页成为 Free<br/>目标建立自身上下文和普通分配器"]
    F --> A["归档消费结束<br/>完整页后期归还"]
```

x86 三系统 smoke 的用户态执行与文件写读证明启动链连通；它们本身不能证明某个旧 loader 物理页已经被再次分配。验收报告必须分别注明这类运行证据、归档实际插入分配器的数量，以及 LoongArch 逐指定范围取得普通页并写读的证据。
