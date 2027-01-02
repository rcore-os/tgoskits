## someboot 必备条件

- 保持固件入口二进制接口。统一可扩展固件接口入口携带 `image_handle` 和 `system_table`，直接启动参数不同。
- 风险转换前建立早期控制台，并保证退出固件服务或启用内存管理单元后仍有不依赖启动服务的控制台。
- 地址转换辅助函数使用前，先取得内存映射和内核映像物理范围。
- 重定位或切换高地址后，使用运行时安全符号地址辅助函数，不直接使用编译期地址。
- x86_64 直接位置无关可执行启动在进入 Rust 前，由裸函数和相对指令指针入口应用受支持的 `R_X86_64_RELATIVE`。统一可扩展固件接口头可以共用头部节，但原始入口符号仍是直接加载入口，加载偏移后其物理地址保持有效。
- AArch64 需要在 Rust 全局保存异常级转换状态时，把它传入重定位后入口，不能在重定位前写可重定位静态变量。统一可扩展固件接口的 `efi_pe_entry` 先调用 `relocate::try_apply`。若重定位失败，恢复固件栈并返回 `EFI_LOAD_ERROR`，此时尚未调用启动服务。成功后在公共异常级设置前初始化统一可扩展固件接口、扁平设备树和高级配置与电源接口，不能重进会清理未初始化数据段或覆盖已取得设备树地址的直接启动路径。
- 未初始化数据段只清理一次，且先保存其中的入口数据。
- `tls` 与 `uspace` 同时启用时采用 `uspace` 的寄存器所有权，不启用内核 TLS。相关软件包在 `build.rs` 由 `CARGO_FEATURE_TLS` 存在且 `CARGO_FEATURE_USPACE` 不存在派生内部 `kernel_tls` cfg；Cargo feature 必须完整转发到 `cpu-local` 和启动层，自定义 cfg 不跨包传播。`someboot::Build::kernel_tls` 与源码 cfg 消费同一次计算结果，不能使用 AArch64 启动调整后的 `Build::uspace` 反推内核 TLS。
- 线程局部存储与无线程局部存储使用不同链接布局。后者拒绝 `.tdata` 和 `.tbss` 并省略 `PT_TLS`；前者保留线程局部存储程序头和启动数据。
- LoongArch 开放虚拟机固件同时取得固件设备树配置表和高级配置与电源接口根系统描述指针，但不由 someboot 或 somehal 再从这些表探测实时时钟。动态路径先使用统一可扩展固件接口运行服务 `GetTime`；固件时钟不可用时，由 `ax-driver` 处理 `loongson,ls7a-rtc` 或 `LOON0001`。
- 启用对称多处理前分配并对齐启动栈、逐处理器区域、次处理器栈、启动参数和页表；启用中断、定时中断、内存管理单元错误或次处理器前安装陷阱向量。
- x86 QEMU 的 CPUID 时间戳频率必须合理。优先可信虚拟化计时叶，再用 CPUID 计时数据、可编程间隔定时器校准，最后才用处理器基础频率。
- x86 QEMU 只初始化一次 LAPIC 或 x2APIC，并把 APIC 标识视为固件标识，不视为逻辑处理器索引。x2APIC 启用时使用模型特定寄存器；处理器间中断等待有界；xAPIC 拒绝高于 255 的次处理器启动或目标；外部输入输出中断控制器传统中断编程留在运行时 `X86IoApicIntc`。依赖完成 LAPIC 启用后，显式屏蔽并读回 LVT LINT0 和 LINT1，同时保留投递配置；写零会清除掩码位，不会设置。
- AArch64 的 someboot `hv` 只用于异常级 2 内核。非 `hv` 异常级 1 启动按启动异常级选择定时器：异常级 2 可用时用 CNTP，否则用 CNTV，并让设备树中断索引一致。一次性间隔用 64 位 CVAL 和环绕绝对截止时间，不能在间隔可能越界时用 32 位 TVAL。次处理器入口跨内存管理单元启用和异常级转换辅助函数显式保存处理器元数据指针，裸汇编使用辅助函数返回寄存器，不假设暂存寄存器跨 Rust 调用保持。
- RK3576 ROCK 4D 的固件、设备树、串口、对称多处理、时钟复位单元、电源管理单元和板卡验证遵循 `references/boot-debugging.md`，未确认完整交接契约前不要诊断存储或次处理器。
- RK3588 eMMC 高速初始化遵循仓库 `docs/design/rk3588-cqhci-block-queue.md`：区分 VCC 与 VCCQ、SD CMD11 与 eMMC 直接信号选择，先确认 DLL 和实际调谐成功，再启用卡端与主机 CQE。不能把 Linux 的 HS400 能力当作本驱动 HS200 的验证结果；运行时停止失败必须同时保留描述符与载荷 DMA。修改此路径后先完成源码审核与定向验证，再按板卡恢复规范上板。
- 页表覆盖体系结构需要的身份或固件访问、直接映射、内核高地址、设备资源和逐处理器数据；页表写入、启动参数和次处理器释放周围执行地址转换缓存、缓存维护和体系结构屏障。
- 把硬件内存管理单元启用、直接映射或内核空间可寻址、最终内核重定位视为不同状态。通用重定位检测使用最终 `VM_LOAD_ADDRESS`，不能使用更宽的体系结构内核或直接映射范围。AArch64 从 SCTLR.M 启用到跳入重定位入口之间禁止串口日志，仍在重定位前路径执行时地址辅助函数不得切到重定位地址。LoongArch 直接映射窗口只提供早期可寻址，执行到最终高地址 `VM_LOAD_ADDRESS` 后才能认定重定位完成。
- LoongArch 的四级 4 KiB 页表 walker 是构建期契约，CPUCFG `VALEN` 是运行期 canonical 地址能力，两者不能混为动态页表层数。平台按 Linux 的 `vm_map_base = 0 - (1 << cpu_vabits)` 原理发布类型化 lower/upper half：CPUCFG wrapper 返回的 `VALEN` 先减一得到 `cpu_vabits`；PGDL/PGDH 由 `VA[VALEN-1]` 选择。用户 `TASK_SIZE` 和 page-table-backed kernel allocator 必须消费同一不可变布局，不得用板卡 feature 维护第二套地址常量；位宽超出 walker 时返回类型化不支持并停止启动。DMW 的 `PABITS`、缓存属性和物理直映所有权保持独立，不能随 `VALEN` 裁剪。
- LoongArch 的 someboot 和运行期通过 `ax_cpu::boot::tlb_refill_entry()` 引用唯一填充入口，不能从普通异常向量表加固定偏移推导 refill 地址。入口地址通过 PC-relative 方式取得，平台按自身映射转换为 TLBRENTRY 要求的物理地址。遇到零中间目录项立即停止并写入两个零 `TLBRELO`，使原始装载、存储或取指错误进入虚拟内存处理器。不得从物理地址零继续 `lddir` 或 `ldpte`，也不得把含错误虚拟页号的 `TLBREHI` 当作 EntryLo。以延迟 `mmap` 后第一次存储回归和分配器测试验证。
- `ExitBootServices` 之后不得调用启动服务。退出前重试必须使用正确内存映射键序列。

- **kexec 热交接**：发送端和接收端共用 versioned `KexecBootInfo`，接收端在清 BSS 前保存物理窗口指针，使用镜像自有栈，校验记录、内存图、RELA 引用和载荷后才访问。AArch64 的 `.kexec.note` 必须同时归入 text `PT_LOAD`，否则 `objcopy -O binary` 会在错误 LMA 覆盖数据；`PT_NOTE` 只应包含 note 或零填充，不能吞入后续段。跳板在 MMU 关闭前按物理地址执行，AArch64 应为它建立独立的低半页表并只写入 TTBR0，不能复用内核地址空间中可能已被 vmap 占用的低地址；RISC-V 使用 `satp=0`、`fence.i` 和硬件 hart ID。两架构都必须以新内核实际输出为切换判据，不能用冷启动成功替代。
- **热切换发送端**：ArceOS `warm-handoff` 与 Starry `kexec-two-hop` 共用 `someboot::kernel_image::probe_layout`、`Probe::prepare` 和 `someboot::kexec::Trampoline`。目标 ELF 必须恰有一份兼容的 `Someboot` 热入口声明。准备阶段复制跳板并在 RISC-V64 上取得启动硬件线程标识；设备停稳后，确认最终页表覆盖跳板的恒等地址、载荷和指令缓存已同步，才可调用 `Trampoline::enter`。宿主预检不代替客体内 `ax_runtime::handoff::supported()` 的设备准入。
- **交接记录**：`KexecBootInfo` 通过 `set_cmdline()`、`push_map()` 和 `push_reclaim()` 管理定长载荷。`seal_memory_map()` 在取切片前检查计数，完成区间校验后才替换内存图和退役清单。`reclaim_ranges()` 的次序对应分配器回执位。普通交接和热交接共用 `handoff::memory::memory_kind` 的编码，但各自校验记录版本和字段。
- **热入口重定位**：AArch64 和 RISC-V64 的 `apply_hot()` 用相对程序计数器的寻址方式取得 `_head`、`__rela_dyn_begin` 和 `__rela_dyn_end`。`elf::hot` 复用 `precheck_hot_relocations()` 核对镜像起点和实际表边界。记录声明空表时，镜像的两个表边界必须相等；非空时，起止地址必须逐一匹配，再复用冷启动重定位检查。切换到高地址后，`reset_hot()` 通过同一公共模块选择恢复范围，架构层负责重定位类型和缓存同步。
- **热入口排错**：检查最终目标 ELF 中从 `_kexec_entry` 到重定位完成前的反汇编，不能通过尚未修正的全局偏移表取址。预检失败时不进入 `kexec_primary()`。在 `wfi` 循环查看 AArch64 的 `x0` 或 RISC-V64 的 `a0`：`1` 表示重定位执行失败，`2` 表示记录无效，`3` 表示镜像起点不符，`4` 表示 RELA 边界不符。
- **热启动内存规划**：`direct_plan()` 从交接记录取得内存图和 initramfs，不再追加设备树 RAM 或读取旧的 `/chosen/linux,initrd-*`。仍按设备树排除 `no-map` 页，只有 `execute_primary()` 能发布内存规划接受的归档。
- **交接页表**：内核地址范围从零开始且超过一个根表窗口时，`HandoffPageTable::prepare()` 按当前页表有效位宽复制一轮根表项。高地址内核保留原始基址和范围。遇到 `cannot copy terminal kernel mappings` 时，先核对启动日志中的 `kernel aspace` 和 `PageTableRef::valid_bits()`，保留通用页表对跨窗口复制的拒绝。
- **旧页回收**：在 `ax_mm::init_memory_management()` 完成后、启动调度器和次核前，经 `ax_plat::boot::complete_kexec_boot_takeover` 将旧页交给分配器。仅成功接纳的区间可在下一轮准备时恢复为可分配内存。双架构 `warm-handoff` 应在非零接纳后再次准备内存图。
- **归档页回执**：普通启动数据和可回收的 initramfs 页都编码为 `BOOT_DATA`。`prepare_memory_map()` 与 LoongArch EFI 的 `export_map()` 都通过 `BootMap::reclaim_initramfs()` 核对回执。只有分配器已接纳、且完全落在当前内核 `reclaimable_archive_pages()` 范围内的整页才能转为 `FREE`。下一内核的 `initrd` 不能证明旧页归属，旧执行上下文仍单独通过 `reclaim_kexec()` 处理。

## CPU 启动容量

容量发现与归一化由 someboot 的 `fdt::CpuCapacities` 完成，按启动层选中集合的硬件 ID 匹配节点，不以设备树顺序重建逻辑编号。容量与元数据填充必须复用同一个 `CpuIdIter` 的来源选择；仅 FDT 拓扑允许读取 FDT 容量，ACPI 拓扑在没有自身容量实现时统一使用 1024，不能因两个固件表中的数字 ID 相同而混用。完整容量随 `PerCpuMeta` 在最终高地址初始化并通过已有 Release/Acquire 发布；运行期经 `CpuTopologyIf::cpu_capacity()` 读取，不解析固件、不新建惰性容量表。参照 [CPU 启动容量设计](../../../../docs/design/cpu-capacity-topology.md) 中固定 Linux 版本的整组缺失回退、等频假设和零容量语义。没有可信容量来源时全部为 1024，禁止按 A55/A76 型号猜权重；整数归一化可能为零，消费者须处理后才能除法。

## 对称多处理启动规则

1. 从固件发现已启用处理器，固件标识与逻辑处理器标识分离。
2. 检查处理器索引边界，不假设硬件线程、高级可编程中断控制器、MPIDR 或处理器标识连续。
3. 为每个次处理器准备独立启动参数，包含栈、页表、内核入口、类型化逐处理器区域和逻辑标识。
4. 执行体系结构处理器启动传输前，把启动参数和页表刷新到其他处理器可见。
5. 次处理器路径先初始化地址窗口、栈、页表、处理器局部寄存器契约、陷阱向量、定时器和中断，再进入通用次处理器代码。处理器离线时安装最终 `CpuAreaRef`，之后只能通过有作用域 `CpuPin` 访问；不得先发布原始基址再初始化可能失败的状态。
6. 次处理器的操作系统逐处理器寄存器尚未初始化时，通过 `somehal::irq::init_secondary_boot_irqs(cpu_id)` 的缓存控制器性能敏感路径设置中断和定时器，不得取得 `rdrive`、中断域或通用路由锁。
7. 调试次处理器失败时先用物理地址标记；自身映射和陷阱状态就绪前，串口日志可能不可用。
8. 体系结构唤醒传输与通用启动同步分离。someboot 的体系结构钩子负责投递 PSCI、SBI、邮箱或 INIT/SIPI，并在支持次核下电的架构（RISC-V 64 SBI HSM `hart_stop`/`hart_get_status`、AArch64 PSCI `cpu_off`/`affinity_info`）通过唯一 `cfg_select!` 装配点提供 `cpu_off_current` 与 `secondary_cpu_power_state`；无固件停核能力的架构不提供伪实现。`somehal::power` 管理带单调停核代次的逐处理器启动握手 `DEAD -> KICKED -> ALIVE -> SHOULD_ONLINE -> STOPPING -> DEAD`。次处理器进入 somehal 后报告 `ALIVE`，等待主核放行再进入操作系统；次核停机时先递增代次进入 `STOPPING` 再调用固件（固件拒停时按同代次原子回滚），主核侧 `secondary_cpu_power_state` 在查询固件前取快照，只有观察到固件确认 `Stopped` 且代次与 `STOPPING` 匹配时才回收为 `DEAD`，快照失效或比较交换失败时返回 `Transitioning` 而不放行旧结果，避免并发查询 ABA 竞态与提前重拉起。可变状态放在可复制跳板元数据外，并与稍后调度器在线发布分离。不得用全局最后处理器标识、体系结构局部完成、超时重试或调度器在线标志代替。生命周期通过不可阻塞、不可复制的 `start_secondary_cpu`、`status`、`release` 句柄暴露；观察状态不能释放，只有匹配的存活句柄可以释放。单个在途传输通过不可阻塞比较交换声明。句柄丢弃、上层超时、取消或部分传输错误仍保持所有者声明，因为迟到 x86 次处理器可能使用共享跳板。不得增加取消、重试、后备或 someboot `Future`；未来异步上层需要真实唤醒器和终结取消语义。十秒同步轮询策略属于 `axplat-dyn::PowerIf`。x86 的 SIPI 使用 Linux `APIC_DM_STARTUP` 即 `0x600`，不能带 INIT 电平位。与 `docs/design/someboot-secondary-cpu-startup.md` 一致。
