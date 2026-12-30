# RK3588 客户机任务切换测量契约

## 1. 测量对象

测量对象是 AxVisor 上 ArceOS 客户机的任务切换。`tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/guest` 的 `bench_switch()` 测量主任务与 peer 的 yield 往返，`tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/task_switch.rs` 负责客户机生命周期和输出完整性；这与宿主 vCPU 的调度切换不是同一个指标。

### 1.1 工作量与单位

常规运行保留 30 轮，每轮 10,000,000 次切换。专用时延配置运行 3 轮，每轮的切换次数和计时区间相同。每个采样区间包含两次切换，PMU 周期和系统计数器时间按两次切换均摊。`TASK_SWITCH_SUMMARY` 的 `avg_cycles` 是平均每次切换的周期数，800 周期目标按此量判定；逐轮均值和最小、最大值必须同时保留，平均达标不代表最坏时延小于 800 周期。

`AXTEST_SUITE_OK` 目前只证明客户机完成了约定工作量并给出有效测量，不包含性能上限承诺。报告必须把功能通过与性能达标分开，不能以成功标记替代周期数据。

### 1.2 计时边界

`bench_switch()` 的区间包含客户机调度、原子交接以及 peer 对 GPIO3_C6 的低电平写入；主任务的高电平写入位于计时终点之后。`cycle::cpu_cycle()` 的读数屏障也是观测路径的一部分。原始指标不扣除仪器成本，不删除 GPIO 信号，不改变往返次数定义。

分层诊断可以单独测量 GPIO、计数器读取与调度阶段，但必须使用独立名称记录，不能将扣除开销或插桩后的数据写成原始完整基准结果。GPIO 访问若作等价修复，保持引脚、信号、计时位置及其他引脚不受影响的契约，单独说明仪器成本变化。

## 2. 调度契约

客户机主任务与 peer 使用 `SchedulePolicy::fifo(RtPriority(80))`；宿主通过 `VmCreatePlan::vcpu_schedule_policy` 独立配置 vCPU 任务。两个层次的策略不能互相推断。`cpu_num = 1` 和 `max_cpu_num = 1` 也不等于最终产物关闭了编译期 SMP 能力，必须核实构建特性。

### 2.1 Linux 参考

调度语义以 Linux v7.1、提交 `8cd9520d35a6c38db6567e97dd93b1f11f185dc6` 为对照。`kernel/sched/rt.c::yield_task_rt()` 仅轮转当前优先级链，之后 `pick_task_rt()` 经全局优先级位图选择最高可运行 RT 任务；不能在存在更高 RT 优先级任务时直接复用当前链的队首。

`kernel/sched/core.c::__schedule()` 的 rq 所有权、时钟更新和 `finish_task_switch()` 的 release-before-unlock 顺序继续约束共享实现。已有契约见 [ax-task RT 审计](ax-task-linux-v7.1-rt-audit.md)。

### 2.2 优化边界

普通 FIFO yield 已采用 linked RT 节点和跨切换 rq baton。任何后续调整都必须保留 task→rq 锁序、唤醒请求不丢失、previous 在裸切换完成后才释放物理所有权、current 发布至裸切换之间不可失败、RT 带宽记账与 RR quantum 等不变量。

`RealtimeRunQueue::yield_current()` 在同一个 rq 临界区内轮转当前优先级并取最高优先级的 RT 队首。即使高优先级任务在进入 yield 前刚就绪，也按优先级选择。上层继续检查 Stop、Deadline 与 RT 限流，入选节点由 rq 持有至切换尾部。同优先级链已有其他任务时，`realtime_current_remains_selected()` 直接进入切换选择，选队首时再读最高优先级位图。

配置选择必须对应可解释的部署能力，不按测试名、固定优先级或门槛选择隐藏路径。关闭通用能力的成本与功能影响须明确记录，不能静默改变默认行为。涉及 CPU binding、安全检查或 FPU 策略的契约变化需要单独设计确认，不以性能目标替代健全性证明。

### 2.3 标准库内存复制

本应用使用真实 Rust 标准库，`std::thread::yield_now()` 经 `ax_std::os::libc_compat::sched_yield()`、`ax_posix_api::sys_sched_yield()` 进入调度器，并非直接调用 mini-std 的线程入口。编译器生成的聚合值转移也会调用同一兼容层导出的 `memcpy()`，因此内存复制属于客户机执行路径的一部分。

内存复制由 `components/compat/ax-std/src/os/libc_compat.rs::memcpy()` 负责，而不是调度器。其既有 C ABI、返回目标地址、不重叠内存复制语义和任意字节对齐输入保持不变；不创建新的公共 API、不分配内存、不改变锁或任务状态。复制必须允许源对象包含未初始化 padding，不把原始存储解释成已经初始化的整数或引用；任何宽标量访问都要求已证明的源、目标对齐与完整长度，不越界读取或写入。零长度不访问内存。不同对齐关系继续使用合法的窄访问，不能通过关闭严格对齐、开启内核 SIMD 或访问 MMIO 获得收益。

Linux v7.1 的 `lib/string.c` 定义正常内存复制契约，`arch/arm64/lib/memcpy.S` 以标量批量转移避免逐字节循环。后者依赖普通内存未对齐访问的实现选择不能直接用于本项目 MMU 前的严格对齐路径。此处复用现有兼容层边界，以符合 Rust 原始存储规则的标量访问实现同一契约；不照搬 Linux 的未对齐访问，也不调整调度算法。

### 2.4 GPIO 单引脚写入

`tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/guest/src/gpio.rs::set_gpio_bit()` 的责任是更新选中引脚，不拥有同 bank 的其他输出。RK3588 GPIO V2 的数据寄存器以高 16 位选择本次写入的有效位，因此单引脚操作应只写对应半区的目标数据位与 write-enable 位，不读回并重写整个 bank。显式 `gpio3_clear_all()` 继续拥有原来的整 bank 清零语义，不能混用两种操作。

Linux v7.1 `drivers/gpio/gpio-rockchip.c` 的 `rockchip_gpio_writel_bit()` 对 V2 采用相同单引脚 masked write。映射存活、32 位易失访问、引脚初始化和原有访问顺序保持不变，不移出计时区间、不删除 GPIO 信号。GPIO 访问属于仪器开销，与通用 `memcpy` 的运行成本分开归因。

### 2.5 固定 CPU 的构建模式

此场景的单 vCPU 固定在 RK3588 的 Cortex-A76 核 `cpu@400`。显式选择 `target-cpu=cortex-a76` 可以让编译器使用该 CPU 的指令能力和代价模型；该镜像不能再当作可迁移到任意 ARMv8-A CPU 的通用产物。此选择只属于客户机构建配置，不传递给在其他物理核上启动的 AxVisor 宿主，也不改变工作区的通用 AArch64 目标 JSON。

性能模式保留 `-Zstack-protector=strong`、`-Ctarget-feature=-neon`、共享目标 JSON 中的 `+strict-align` 和既有 soft-float ABI，并采用裸机路径已经使用的 `-Cllvm-args=--max-store-memcpy=16` 短复制代价策略。后者不改变访问对齐是否合法，也不新增运行期分支，相关约束见 [短复制内联设计](aarch64-inline-copy.md)。不在命令行重复传递会触发不稳定特性警告的 `+strict-align`。

两份客户机构建配置通过根级 `CommonConfig.rustflags` 数组追加 CPU、NEON 与短复制参数，不使用 `[env] RUSTFLAGS` 替换 axbuild 生成的 target 参数。栈保护由 `toolchain_rustflags_for_mmu()` 提供，`DWARF=y` 的调试信息和帧指针、`BACKTRACE=y` 的帧指针保持生效；显式环境覆盖仍遵守 Cargo 的既有优先级。共享接口及兼容边界见 [构建参数追加契约](axbuild-rustflags.md)。

编译器可能改变原子操作的指令选择，但该构建模式不改变 Rust 原子内存序、调度策略、rq 所有权与 IRQ 协议。

### 2.6 配置归属

任务创建时通过 `ThreadBuilder::policy()` 选择 FIFO、RR 或 Fair，通过 `ThreadBuilder::affinity()` 指定允许放置的 CPU。基准用前者创建 FIFO peer，已经运行的主任务通过 `ThreadHandle::set_policy()` 进入同一优先级。客户机线程的这两项设置只描述客户机内部的调度，宿主 vCPU 仍由宿主选择调度策略和物理核。

运行队列时钟、空调度请求和切换收尾走共享实现。相同紧迫度的 FIFO 切换可以通过 `finish_owner_selection()` 的共同判断直接返回。只有固定拓扑确实包含一个 CPU 时，`RuntimeSchedulerFrameGuard::refresh_current_cpu()` 才省去恢复时的 CPU 查询。任务的亲和掩码可以在运行期间修改。

`runtime.scheduler_tick_ms` 属于镜像的运行时配置。ArceOS 用它安排周期性 clockevent 和公平负载均衡。需要进一步隔离周期 tick 时，应由调度器根据每个 CPU 的运行队列状态决定是否停启，兼顾同 CPU 的其他任务和唤醒。目标 CPU 与内联设置由镜像构建配置的 `rustflags` 传给编译器。

## 3. 运行入口

应用与持续集成共用 `axvm` 的 `task_switch` 内核测试入口和客户机测量程序；板卡服务类型与资源路径分别由各自配置维护。

### 3.1 应用入口

`apps/axvisor/normal/board-ballpick-robot/task-switch/` 维护应用板卡的宿主、客户机与启动配置。`guest-builds.toml` 声明宿主之前的客户机构建，`configs/guest-build.toml` 选择客户机能力与代码生成参数，`configs/task-switch.toml` 约束 CPU 绑定和直通资源。

### 3.2 基准入口

`tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/` 维护持续集成性能入口。其 `guest-build.toml`、`task-switch.toml` 与应用入口保持相同的工作量、客户机构建参数和测量语义；板卡类型及相对资源路径按基准场景配置，不从服务名称推断硬件兼容性。

### 3.3 专用时延配置

`tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/latency/` 提供独立宿主和客户机构建，用于复现实板短窗口的 FIFO 切换峰值。两份构建都显式选择 `task-switch-latency` 并把 `runtime.scheduler_tick_ms` 设为 60000。设备与任务的一次性定时器仍由原有 clockevent 管理。该周期也影响常规任务的调度与均衡，因此配置只用于固定到 A76 的单 vCPU 基准。

从仓库根目录执行以下命令。主线配置的镜像与完整 30 轮用例仍可按上一节运行。

```bash
profile=tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/latency
cargo xtask ktest board -p axvm --test task_switch -b orangepi-5-plus \
  --config "$profile/host.toml" --board-config "$profile/run.toml"
```

进行对照时，在同一板卡上只把 `host.toml` 与 `guest-build.toml` 的 `runtime.scheduler_tick_ms` 都改为 10，再用相同的运行命令。需要固定物理板时可用单板注册类型，例如实验室的 `--board-type OrangePi-5-Plus-robot`。两次运行均先执行 1 亿次读计数器和 100 次线程创建，再由宿主用例检查 3 轮各 1,000 万次切换。每轮的 `TASK_SWITCH_TIMER_IRQS` 记录客户机计时中断次数，最大 `max_cycles` 用于比较观测峰值。

Linux v7.1 的 `sched_can_stop_tick()` 使用运行队列状态决定是否需要周期 tick。此配置保留周期计时，只延长间隔，适合测量第一个周期到期前的短窗口。常驻场景需要在宿主和客户机分别根据本地调度状态停启 tick，并在跨核状态更新时重新检查计时要求。

## 4. 指令级诊断

### 4.1 双 FIFO 任务的实际切换路径

`arceos-scheduler-latency-bench::run_worker()` 可以在单 CPU AArch64 QEMU 中复现同优先级 FIFO(80) 任务的连续交接。使用 `qemu-aarch64` 构建预设和 `DWARF=y`，目标 CPU 设为 Cortex-A76，关闭 NEON，再在 QEMU 参数中加入 `-gdb`。用同一 ELF 的反汇编定位 `run_worker()` 测量循环里调用 `yield_current_cpu()` 的指令，运行过预热后在该处停止。单步记录 PC 与 SP，直至执行回到原调用点的返回地址和原任务的栈。

一次双向交接的调度路径如下。两次切换都会经过同一条路径，恢复的是另一任务此前暂停的调度栈。

```mermaid
flowchart LR
    A["yield_current_cpu<br/>关闭本地 IRQ 并进入调度"] --> B["yield_current_in_scheduler_frame<br/>锁定并更新运行队列时钟"]
    B --> C["RealtimeLevel::move_to_back<br/>轮转同优先级链并选择任务"]
    C --> D["execute_switch_plan<br/>准备 CPU 绑定与切换"]
    D --> E["context_switch_raw<br/>保存和恢复寄存器及栈"]
    E --> F["complete_context_switch_in_scheduler_frame<br/>完成上一任务交接并释放 rq 锁"]
```

一次带 DWARF 的 Cortex-A76 QEMU 构建中，三个稳定往返各执行 3,651 条指令，`context_switch_raw` 每次执行 23 条。每次票锁检查第一次即通过。运行路径未进入等待指令、复制函数或原子重试循环。运行队列时钟、固定优先级选择与发布、运行时保护状态以及切换前后的 CPU 绑定均执行了额外指令。QEMU 默认在单步时屏蔽中断和定时器交付。原始板测的 `std::thread::yield_now()` 还经过标准库兼容层，计时区间包含 GPIO 和 PMU 读数。 [QEMU 单步选项](https://www.qemu.org/docs/master/system/gdb.html#changing-single-stepping-behaviour)

### 4.2 对照实现与时延归因

Zephyr 把协作式寄存器切换与调度选择分开，并按任务规模提供不同就绪队列。FreeRTOS 的 `taskSELECT_HIGHEST_PRIORITY_TASK` 可用架构位图找最高优先级，再在该级队列轮转。AxVisor 客户机已经用 RT 位图与链表完成相同类别的选择，宜先减少热路径上的固定工作。 [Zephyr 调度文档](https://docs.zephyrproject.org/latest/kernel/services/scheduling/index.html) [Zephyr AArch64 切换](https://github.com/zephyrproject-rtos/zephyr/blob/v4.3.0/arch/arm64/core/switch.S) [FreeRTOS 内核实现](https://github.com/FreeRTOS/FreeRTOS-Kernel/blob/V11.1.0/tasks.c)

ECRTS 2020 的 Linux 分析将调度时间拆解为若干事件间隔。中断隔离研究则说明了跨核中断和定时器干扰对尾延迟的影响。这个基准同时保留 PMU 峰值与客户机计时中断次数，用分段诊断定位固定成本，用未插桩的板测确认峰值。 [Demystifying the Real-Time Linux Scheduling Latency](https://drops.dagstuhl.de/entities/document/10.4230/LIPIcs.ECRTS.2020.9) [Towards Deterministic Sub-0.5 μs Response on Linux through Interrupt Isolation](https://arxiv.org/abs/2509.03855)

### 4.3 RK3588 复测

同一块 `OrangePi-5-Plus-robot-1` 按 §1 的计时区间测量，每次运行 3 轮，每轮 1,000 万次切换。基线提交 `1e30e29aba` 至本次开发基点 `54f2b3c4d5` 仅有文档改动。早期实验用 LLVM 内联阈值 1200 测量累计收益，当前实现将切换收尾的判断放入共享路径，并采用主线客户机构建参数。

| 镜像 | 最小周期 | 平均周期 | 平均时延（ns） | 逐轮最大周期 |
| --- | ---: | ---: | ---: | --- |
| 主线基线 | 748 | 793 | 1008 | 887 / 869 / 868 |
| 通用优化版 | 701 | 744 | 948 | 802 / 807 / 801 |
| 早期内联实验 | 623 | 666 | 852 | 738 / 731 / 751 |
| 同一内联实验镜像复测 | 625 | 672 | 860 | 737 / 743 / 742 |

表中的四组配置均采用 60 秒 tick，每轮客户机计时中断均为零，四组都通过 `AXTEST_SUITE_OK`。内联实验的两次运行对应同一份客户机 ELF。另一次诊断记录到后两轮峰值出现的往返样本索引为 20,305 和 26,716。

把通用优化版宿主和客户机的 tick 切换到默认的 10 ms 后，平均值为 750 周期，逐轮峰值为 6,859、5,236 和 5,030 周期，客户机计时中断次数为 996、995 和 997。这次对照同样通过 `AXTEST_SUITE_OK`。在这组短测中，tick 设置对峰值的影响远大于对平均值的影响。
