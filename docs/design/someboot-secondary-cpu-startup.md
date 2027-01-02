# someboot secondary CPU 启动握手

## 状态

本文定义 someboot 的次核启动与下电入口、以及 somehal 的平台层同步契约。它覆盖四种架构的共同生命周期、架构 transport 与固件停核边界、per-CPU 存储、非阻塞启动/电源状态查询接口，以及它与上层超时策略和 OS scheduler online 状态的关系。修改这些边界时必须同步更新本文和 `arch-platform-porting` skill。

## 问题与成功标准

旧 x86 路径用一个全局 `AP_BOOTED_ID` 和私有启动锁确认 AP 到达架构入口，并在 500 ms 后超时。其他架构则只以 PSCI、SBI 或 mailbox 调用返回作为启动完成。统一 per-CPU 握手后，同步 `cpu_on()` 又把 prepare、transport、查询、10 秒超时和 release 固定在一次阻塞调用中，上层既不能轮询，也不能接入未来的真实异步唤醒源。同时，早期状态机只有单向启动路径，缺少将次核交还平台固件并在固件确认停机后安全回收为可重拉起状态的能力。

本设计的成功标准是：

- 每个 logical CPU 都有独立的带单调停核代次的 `DEAD -> KICKED -> ALIVE -> SHOULD_ONLINE -> STOPPING -> DEAD` 状态；
- BSP 只能释放实际报告 `ALIVE` 的目标 CPU；
- 四架构唤醒 hook 只发送 PSCI、SBI、mailbox 或 INIT/SIPI 请求；支持次核下电的架构（AArch64、RISC-V 64）经统一装配点封装固件停核与电源状态查询，不支持的架构不提供伪实现；
- secondary 在进入 OS runtime 前报告 `ALIVE`，并在 BSP 明确释放前等待；已退出运行时参与的 secondary 可在关中断下主动调用停核进入 `STOPPING`，并在另一处理器观察到同代次固件 `Stopped` 后回收为 `DEAD` 供重新拉起；
- x86 BSP 和 AP 在进入 kernel runtime 前装载同一完整 `CR0_STATE`，其中 `WP=1`，且不继承 reset-time `CD/NW`；
- somehal 的 `start/status/release` 与 `stop_current_cpu/secondary_cpu_power_state` 接口由调用方观察到达和停机并决定等待时限；
- 同一时间只有一个不可复制的 typed handle 拥有共享启动 transport；
- `axplat-dyn` 保持同步 `PowerIf` 契约，在 10 秒内轮询并返回可匹配的 `CpuOnError::AliveTimeout`，同时透出 `cpu_off_current()` 与 `cpu_power_state()`；
- `PerCpuMeta` 继续保持不可变 trampoline ABI。

非目标包括上层 OS 运行期 CPU hotplug 编排与任务迁移、someboot `Future`、启动 cancel/retry、fallback transport、scheduler online 发布、timer/clockevent 生命周期重构，以及 secondary 进入 OS 后的失败回滚。

## Prior art

设计对照本地 Linux v7.1 源码 commit `8cd9520d35a6c38db6567e97dd93b1f11f185dc6`：

- `arch/x86/include/asm/apicdef.h` 将 `APIC_DM_STARTUP` 定义为 `0x00600`；SIPI 是 edge-triggered delivery，不携带 INIT 的 level-assert 位。
- `kernel/cpu.c` 的 `cpu_up()` 对调用方仍表现为同步事务，但内部将 architecture kick、AP completion 和 CPU hotplug 状态推进分成不同阶段。
- `arch/x86/kernel/smpboot.c` 将 INIT/SIPI 发送和 AP 后续启动阶段分开处理。
- `arch/x86/include/uapi/asm/processor-flags.h` 的 `CR0_STATE` 同时包含 `PE/MP/ET/NE/WP/AM/PG`；`arch/x86/kernel/head_64.S` 和 `arch/x86/realmode/rm/trampoline_64.S` 分别为 BSP/AP 直接装载完整状态，`arch/x86/kernel/cpu/common.c::native_write_cr0()` 在运行态检测并补回丢失的 `WP`。
- `arch/riscv/kernel/smpboot.c` 同样把 SBI hart start transport 与 generic secondary completion 分开。
- `include/linux/cpuhotplug.h` 将 CPU bring-up 的 starting 阶段与最终 online 生命周期分开。

TGOSKits 不复制 Linux hotplug 状态机，也不照搬 Linux 的公开同步接口。这里只复用内部阶段化的成熟边界：架构代码负责 wake transport；平台到达启动同步点与 scheduler online 是不同事实；等待策略属于具有时间源的上层。

## 所有权与存储

someboot 预留并映射逐处理器区域。主核进入平台后，somehal 调用 `ax_percpu::initialize_layout()`，在逐处理器区域中构造 `CpuBootSync`，然后发布区域数量和启动记录。内核主级页表就绪后，`somehal::post_paging()` 补齐次核页表根并清理记录缓存。`start_secondary_cpu()` 通过 `POST_PAGING` 确认启动记录已经完成发布。[平台初始化](../../platforms/common/somehal/src/lib.rs) · [次核启动接口](../../platforms/common/somehal/src/power.rs)

`CpuBootSync` 不放进 `PerCpuMeta`。后者由 trampoline 和架构入口按值读取，发布后只包含 stack、hardware ID、logical index、entry 和 page-table 地址。将原子状态塞进该结构会把不可变启动 ABI 与运行时可变同步混在一起。`CpuBootSync` 使用 `#[repr(C)]` 封装单个 `AtomicU64` 状态字：高 60 位为单调递增的停核代次（`generation`），低 4 位为生命周期阶段（`phase`）。

## 状态机

每个 CPU 的生命周期状态在同代次内推进启动握手，并在发起停核时递增代次以隔离并发查询：

```mermaid
stateDiagram-v2
    [*] --> DEAD
    DEAD --> KICKED: BSP prepare_kick (同代次)
    KICKED --> ALIVE: secondary report_alive (同代次)
    ALIVE --> SHOULD_ONLINE: BSP release_alive (同代次)
    SHOULD_ONLINE --> STOPPING: secondary prepare_stop (gen + 1)
    STOPPING --> SHOULD_ONLINE: 固件拒停 abort_stop (同代次)
    STOPPING --> DEAD: BSP reconcile_power_state 确认同代次 Stopped
```

上述状态转移由 `CpuBootSync` 的原子快照与 CAS 严格约束：

- `prepare_kick()` 以 AcqRel CAS 在同一代次内将该 CPU 从 `DEAD` 改为 `KICKED`。
- secondary 经 `__someboot_secondary` 到达 somehal 后，`report_alive()` 以 AcqRel CAS 在同一代次内将自身从 `KICKED` 改为 `ALIVE`。
- BSP 以 Acquire 查询目标 CPU；查询 `ALIVE` 不执行任何状态转换。
- BSP 只对目标 CPU 执行同代次 `ALIVE -> SHOULD_ONLINE` CAS；其他 CPU 报告 alive 不会满足该 release。
- secondary 以 Acquire 读取 `SHOULD_ONLINE`，观察到后才绑定 CPU-local 区域、切换到内核页表并初始化平台中断。
- secondary 调用 `stop_current_cpu()` 时，`prepare_stop()` 以 AcqRel CAS 将 `(gen, SHOULD_ONLINE)` 推进为 `(gen + 1, STOPPING)` 并返回本轮 `CpuBootSnapshot`，随后才调用固件停核；若固件拒绝停核并返回错误，`abort_stop(stopping)` 仅对该快照对应的同一代次执行 `(gen + 1, STOPPING) -> (gen + 1, SHOULD_ONLINE)` 原子回滚。
- `secondary_cpu_power_state()` 允许并发调用，先在调用固件**之前**读取 `CpuBootSnapshot`，再将固件回报交由 `reconcile_power_state(before, firmware_state)` 对账：仅当 `before` 为 `STOPPING` 且固件返回 `CpuPowerState::Stopped` 时，尝试对同一代次执行 CAS `(before.gen, STOPPING) -> (before.gen, DEAD)`；若查询期间快照已变化或 CAS 失败（包括另一查询者已完成回收、重启并进入下一轮 `STOPPING` 的 ABA 交错），一律丢弃旧结果并返回 `CpuPowerState::Transitioning`，不会误回收新一轮停核或提前放行 `prepare_kick()`。
- 当查询前状态为 `KICKED`、`ALIVE` 或 `SHOULD_ONLINE` 且固件返回 `Stopped` 时，统一返回 `CpuPowerState::Transitioning`，且 `DEAD` 与上述阶段在返回固件状态前都会核对查询后快照未变，保证返回 `Stopped` 时软件状态机已稳定处于 `DEAD`。
- 重复 prepare、未 kick 就报告 alive、重复 release 或在非 `SHOULD_ONLINE` 状态发起停核都是状态不变量错误，不隐式 retry 或重置状态。

## 公共接口与启动顺序

somehal 用不可复制、不可构造且带 `#[must_use]` 的 `SecondaryCpuStartup` 表示唯一 in-flight 启动：

```rust
pub fn start_secondary_cpu(logical_cpu: usize) -> Result<SecondaryCpuStartup, CpuOnError>;

pub enum SecondaryCpuStartupStatus {
    WaitingForAlive,
    Alive,
}

impl SecondaryCpuStartup {
    pub fn logical_cpu(&self) -> usize;
    pub fn hardware_id(&self) -> usize;
    pub fn status(&self) -> SecondaryCpuStartupStatus;
    pub fn release(self) -> Result<(), CpuOnError>;
}
```

`start_secondary_cpu()` 先确认次核启动记录已发布。x86 路径随后从 somehal 的平台时钟读取已校准的 TSC 频率，供 someboot 计算 INIT/SIPI 延时。启动请求按以下顺序执行。

1. 以 CAS 获取全局 `ACTIVE_SECONDARY_CPU`；已有启动时立即返回 `StartupInProgress`，不等待锁。
2. 解析 logical CPU 对应的 immutable `PerCpuMeta`；无效目标在 transport 开始前安全归还 owner。
3. 将该 CPU 标记为 `KICKED`。
4. 调用 someboot 的唤醒入口清理启动映像所需的缓存，再发送架构唤醒请求。
5. 返回拥有 logical CPU 和 hardware ID 的 handle，不等待 `ALIVE`。

handle 的操作严格分离观察和修改：

- `status()` 只以 Acquire 读取目标 `CpuBootSync`，将 `KICKED` 映射为 `WaitingForAlive`、`ALIVE` 映射为 `Alive`，没有 CAS 或隐式 release。
- `release(self)` 只在目标为 `ALIVE` 时执行 `ALIVE -> SHOULD_ONLINE` CAS；CAS 成功后才清除 `ACTIVE_SECONDARY_CPU`。consume handle 防止同一次启动被重复释放。
- 非 `ALIVE` release 返回 `CpuOnError::NotAlive`，不会清除 owner。

`axplat-dyn::PowerIf::cpu_boot()` 保持已有同步接口，在具有稳定 somehal timer 的层次执行：

1. 调用 `start_secondary_cpu()`；
2. 轮询 `status()`，看到 `Alive` 后调用 `release()`；
3. 10 秒内未到达 `Alive` 则返回带 logical CPU 和 hardware ID 的 `AliveTimeout`。

对于次核固件下电与电源状态查询，`somehal::power` 提供以下配套接口：

```rust
pub unsafe fn stop_current_cpu() -> CpuOffError;
pub fn secondary_cpu_power_state(cpu_idx: usize) -> Result<CpuPowerState, CpuOffError>;
```

`stop_current_cpu()` 仅在失败时返回 `CpuOffError`，固件接受停核后永不返回。入口先校验本地中断已屏蔽（否则返回 `IrqsEnabled`）、解析当前逻辑 CPU 并拒绝主核 0（`PrimaryCpuNotAllowed`），再通过 `stop_cpu_with()` 完成 `prepare_stop -> 固件停核 -> 失败时 abort_stop`。调用方必须确保当前次核已退出调度器、中断、定时器与 TLB 参与，且不存在依赖返回继续执行的栈帧或 `Drop` 守卫。`axplat-dyn::PowerIf` 通过 `cpu_off_current()` 与 `cpu_power_state(cpu_id)` 向上透出这两个能力（静态单核平台继承返回 `NotSupported` 的默认实现）；`ax-runtime` 的 `start_secondary()` 对超出 `ax_percpu::cpu_num()` 的多余次核优先调用 `cpu_off_current()` 交还固件，不支持或失败时保留原有 `wait_for_irqs()` 回退。

启动句柄返回后由 `axplat-dyn` 等待 AP `ALIVE`。x86 INIT/SIPI 规范要求的短延迟和 IPI delivery 检查仍是一次 transport 调用的组成部分，不能移到无状态查询中。

secondary 的公共启动路径先完成 `per_cpu_trap_init(false)` 并读取自身启动记录，再调用 `__someboot_secondary`。x86 在 somehal 入口检验本地 TSC，之后才报告 `ALIVE`。这时目标 CPU 已使用最终栈并离开架构跳板，调度器、中断和定时器的上线仍由后续初始化完成。

## 串行化与放弃语义

四架构共用一致的单 in-flight 契约。即使 PSCI 或 SBI 平台可能支持并行启动，x86 共享 `0x8000` trampoline 和 boot parameters 在整个 prepare/kick/alive/release 生命周期中都不能被下一个目标覆盖；公共接口不暴露依赖架构的并发差异。

以下情况都不会清除 `ACTIVE_SECONDARY_CPU`：

- 未完成 handle 被丢弃；
- 包装 handle 的异步任务被取消；
- 上层等待超时；
- architecture transport 返回可能发生在部分发送之后的错误；
- 在目标尚未 `ALIVE` 时错误调用 `release()`。

这些情况都不能证明目标 CPU 没有开始执行。开放下一个 trampoline 会让迟到 AP 读取被覆盖的 metadata，因此本次启动被视为本次 boot 的终止性失败，不提供 cancel、retry 或 fallback。只有在 architecture transport 开始前的 metadata/状态 prepare 失败，才能安全回收 owner。

## 平台等待机制

平台启动时调度器和处理器间唤醒尚在初始化。`axplat-dyn` 使用计时器轮询状态并施加超时，somehal 持有启动句柄及其生命周期。

未来具有 timer 和硬件事件唤醒能力的上层可以基于 `SecondaryCpuStartup` 自行包装异步等待，但必须同时满足：

- `ALIVE` 状态变化能触发真实 waker；
- cancellation 被当作终止性启动失败，不能隐式释放或复用 transport；
- 最终仍由唯一 handle 显式执行 `release()`。

## 架构边界

`ArchTrait::kick_secondary_cpu` 只负责唤醒 transport：

- AArch64：PSCI `CPU_ON`；
- RISC-V：SBI HSM `hart_start`；
- LoongArch：boot argument mailbox 和 boot IPI；
- x86_64：共享 trampoline 准备、INIT assert/deassert 和两次 SIPI。

支持固件次核下电的架构额外实现包内能力 trait `CpuOffArch: ArchTrait`，与内部分发适配一起收敛在 `boot/someboot/src/power.rs` 的唯一 `cfg_select!` 装配点内，由 `cpu_off_current()` 与 `secondary_cpu_power_state()` 统一完成参数、中断与元数据校验后分发：

- AArch64：PSCI `CPU_OFF` 与 `affinity_info(..., LowestAffinityLevel::All)`；若固件意外返回成功则映射为错误。`somehal` 的 GICv3 `CpuInterfaceSlot::init_or_reinit` 允许停核后的次核在重新拉起时复用自身槽位重新初始化硬件接口；初始化或重初始化失败会立即 panic，避免静默继续执行。
- RISC-V 64：SBI HSM `hart_stop`（调用前保存并清零 `sie`，若固件拒绝返回错误则恢复 `sie`）与 `hart_get_status`。
- x86_64 / LoongArch64：不实现 `CpuOffArch`，不提供伪实现，入口统一返回 `CpuOffError::NotSupported`。

x86 SIPI 使用 `0x600 | vector`。x86 不再维护 `AP_BOOTED_ID`、架构私有启动锁或 500 ms AP 轮询。通用 `ACTIVE_SECONDARY_CPU` 以非阻塞 CAS 串行化完整 prepare/kick/alive/release 生命周期，也保护 x86 共享 trampoline 在前一个 AP 被显式 release 前不被覆盖。

x86 trampoline 必须直接装载与 BSP 相同的完整 `CR0_STATE`，不能从 INIT 后的 CR0 继承未知位再只追加分页位。这样既保证 ring 0 user-copy 对只读 COW PTE 产生保护 fault，也清除 reset-time `CD/NW`，避免 AP 在禁用 cache 的状态进入运行时。someboot 最早的 per-CPU trap 初始化只读回并校验同一常量；它不在晚期静默修复，从而让绕过 BSP 页表路径或 AP trampoline 的错误入口在调度任务前失败。当前 host CR0 写入只存在于这两个私有启动边界，因此不需要复制 Linux 的通用运行期写入钳制。

## 平台 alive 与 scheduler online

这两个状态源表达不同事实，不能合并：

- somehal 的 `ALIVE/SHOULD_ONLINE` 属于启动 handoff，回答“该 CPU 是否到达平台同步点，以及 BSP 是否允许它进入 OS”。
- OS/runtime scheduler online 回答“该 CPU 的 scheduler、IRQ、timer 和运行时服务是否已经完成发布，可否接收普通工作”。

somehal 的放行先于 OS online 初始化。`axruntime` 的 `ENTERED_CPUS` 继续记录 CPU 是否进入 OS，随后再发布可调度状态。每个阶段有自己的读取方和前置条件。

## 失败与兼容性

`CpuOnError::StartupInProgress` 同时携带 requested 和 active logical CPU；`NotAlive` 与 `AliveTimeout` 携带 logical CPU 和 hardware ID。超时上限固定为 10 秒，但策略由 `axplat-dyn` 执行；someboot 只保留可供上层匹配的 typed error。任何失败都不执行 retry、备用 transport 或假成功。transport 自身错误继续由架构 hook 映射为 `NotSupported`、`AlreadyOn`、`InvalidParameters` 或带上下文的 `Other`。

平台启动 API 由 somehal 提供 `start_secondary_cpu()`、启动句柄以及 `stop_current_cpu()` / `secondary_cpu_power_state()`，someboot 提供 `SecondaryBootTarget` 与次核下电/查询原语。`ax-plat::PowerIf` 保持同步，并新增带 `NotSupported` 默认实现的 `cpu_off_current()` 与 `cpu_power_state()`；`someboot` 与 `ax-plat` 两侧各自维护同义的 `CpuOffError` / `CpuPowerState` 定义，由 `platforms/axplat-dyn/src/power.rs` 完成跨层映射（与既有 `CpuBindError` 模式一致）。`PerCpuMeta` 的布局和含义保持不变。

## 方案比较

| 方案 | 结论 |
| --- | --- |
| 保留各架构私有完成信号 | 拒绝；四架构对“启动完成”的语义继续不同，x86 全局状态仍是额外 owner。 |
| 把状态加入 `PerCpuMeta` | 拒绝；会混合 immutable trampoline ABI 与 mutable synchronization。 |
| 等待 OS scheduler online | 拒绝；会让平台 release 与 OS 初始化形成循环依赖。 |
| someboot 直接返回 `Future` | 拒绝；早期启动没有 executor/waker，无法提供真实异步进展和安全 cancellation。 |
| someboot 同步等待 10 秒 | 拒绝；把查询机制、时间策略和阻塞行为绑定在最低层，无法供轮询或未来异步上层复用。 |
| 超时后 retry 或 fallback | 拒绝；可能对已运行但尚未报告的 CPU 重复 kick，并掩盖真实 bring-up 失败。 |
| 非阻塞 typed handle + 独立 `CpuBootSync` | 采用；状态按 CPU 隔离，查询无副作用，transport 和等待策略边界清楚，并可在最低层确定性测试。 |

## 验证

- x86 单元测试验证 SIPI base 为 `0x600` 且不含 level-assert 位；旧 `0x4600` 必然失败。
- x86 单元测试验证 BSP/AP 共用的 CR0 状态精确为 `0x8005_0033`；`bugfix-ap-cow-write-protect` 动态枚举允许 CPU，把 fork 后的 COW `read()` 写入逐一固定到每个 CPU，校验实际 CPU，并要求父页保持不变。测试另外覆盖 `mprotect(PROT_READ)` 目的页返回 `EFAULT`，但只把它作为 user-memory 权限校验，不作为 WP 的硬件证明；SMP 配置没有 secondary CPU 时直接失败，避免 AP 覆盖被静默跳过。
- 状态机与停核前置检查单元测试验证查询 `ALIVE` 不会 release，只有报告 `ALIVE` 的同一 `CpuBootSync` 可以 release，覆盖非法顺序、未发布 CPU、`stop_current_cpu_with` 复用生产检查顺序（开中断时惰性拒绝 `IrqsEnabled` 不触碰 CPU 查询、未知或未发布 CPU 返回 `InvalidParameters`、主核 0 返回 `PrimaryCpuNotAllowed`、非法阶段不进入固件、固件拒停按同代次原子回滚）、停核回收与二次拉起、`KICKED`/`ALIVE` 期间不误报 `Stopped`，以及 `stale_stopped_query_cannot_reclaim_next_stop_generation` 覆盖的并发查询 ABA 交错（第 1 轮旧 `Stopped` 样本不能回收第 2 轮 `STOPPING`、不放行 `prepare_kick()`，且第 2 轮固件拒停可正常回滚）。
- owner 单元测试验证第二次 start 立即失败、错误 CPU 不能释放 owner、只有显式匹配 release 后下一个 CPU 才能获取 transport。
- 项目标准库测试覆盖 somehal 的握手与停核回收以及 someboot 的布局。`cargo xtask clippy --package someboot`、`cargo xtask clippy --package somehal` 和 `cargo xtask clippy --package axplat-dyn` 各自展开软件包功能与目标组合。
- 四架构 ArceOS `task-ipi` QEMU 用例承接原 `task-smp-online`，逐CPU执行普通任务并核对每个远端硬调用应答，验证实际secondary handoff后运行时可调度及IPI就绪；四架构 `task-cpu-lifecycle` 校验安全状态查询（越界 CPU 返回 `InvalidCpu`、不支持架构返回 `NotSupported`），并在 AArch64（保留 GICv2 覆盖并补测 GICv3 重入路径）与 RISC-V 64 上以 `-smp 5`、`max_cpu_num = 4` 对多余硬件核 CPU 4 完成两轮 `cpu_boot -> cpu_off_current -> Stopped` 真实固件往返；`cpu_off_current()` 的负向前置检查与状态转换由 `somehal` 宿主单元测试负责，不违反 `unsafe` 契约在运行中的主核上触发。
