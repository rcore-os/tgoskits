# ArceOS Rust 测试套件

`arceos-test-suit` 通过真正的 Rust `std` 运行普通功能测试，覆盖标准库到 libc、POSIX 适配层和 ArceOS 的调用链。本目录持有 QEMU 配置及 `suite.toml`，统一登记启动顺序和批次成员的身份、分类、入口与架构。共享测试包位于 [`common/rust`](../../common/rust)：`build.rs` 生成目标函数表，`src/runner.rs` 负责逐项执行、恢复运行器的调度状态和汇总结果，`src/main.rs` 只调用执行器。

RISC-V 的 `dual-plic` 批次共用一次四核双控制器启动。`plic0-uart-rx` 在第一个控制器上依次验证首次注册、同域迁移和不可达目标被拒后的串口接收。每次都要收到指定字节，并在目标 CPU 上看到新的串口中断。如果 READY 输出占用了寄存器，工作线程必须在处理该中断的重试时从硬件读出同一个字节。`virtio-plic-routing` 通过另一个控制器验证块设备完成。两项仍可分别用 `--test-case` 选择，串口用例的通信步骤只在选择它或整批时生效。

串口夹具在 `qemu-*.toml` 中使用有序的 `[[serial_steps]]`。默认情况下，`expect` 匹配去除回车和终端控制符后的完整一行，`send` 原样发送 UTF-8 字节，不追加换行。最后由 `shell_check_steps` 检查整个批次成功。AArch64 的 PL011 首轮另有 `pl011_late_byte`，在调试器确认接收 FIFO 已空时注入最后一个字节。所有步骤共用原超时和失败条件。

配置 `udp_echo_feature` 的步骤只在选中对应测试时生效。`net-http` 在 5555 端口完成两次回显后，再用 8 字节大端序编号登记本轮的 UDP 对端。网卡队列归还旧缓冲、重新启用中断并确认空闲后，客体打印 `NET_IRQ_READY` 和 16 位十六进制编号。宿主读到完整行后，用原回显套接字把 `send` 和该编号的 8 字节发回登记的对端。测试要求本轮硬中断在队列所属 CPU 上调度轮询并发布带编号的帧，随后核对数据报来源和完整内容。普通 HTTP 和 UDP 通信允许由轮询直接完成。

同一批次的 `net-http` 还在同一个 `ax_std::net::UdpSocket` 上检查广播权限。默认和关闭后发送广播均须返回 `PermissionDenied`，开启后须接受完整数据报。Axloader 的 AArch64 QEMU 用例另行捕获广播帧并核对设备身份。

## 1. 接口边界

接口选择取决于测试要证明的行为。普通功能优先使用标准库；只有标准库无法表达的 Linux ABI 或内核能力才使用更低层入口。

### 1.1 标准库与 libc

`std` 必须指向工具链提供的标准库，不能通过 `extern crate ax_std as std` 替换。`ax_std` 作为运行时链接依赖提供 libc 符号；`axbuild` 的 `RustStd` 路径选择 musl 目标、链接 ArceOS，并经 `run_main` 进入 Rust 标准启动流程。

`task/mutex.rs` 使用 `std::sync::{Mutex, Condvar, Barrier, mpsc}` 检查互斥、通知和数据发布，futex错误优先级并入同一组。`task/tls.rs` 使用 `thread_local!` 检查线程隔离和退出析构，`mem/test.rs` 的对齐分配通过 `std::alloc`，文件、网络、时间及普通线程分别使用 `std::fs`、`std::net`、`std::time` 和 `std::thread`。

`io_mpx/syscalls.rs` 使用 `std::io::pipe` 创建管道，由 `std::fs::File` 管理描述符、读写及关闭。标准库没有 eventfd 和 epoll 接口，因此这些操作使用 `libc` 的函数、常量和 `epoll_event` 布局。`task/mutex/futex.rs` 通过 `libc::syscall` 验证错误优先级，不直接调用 `ax_std::os::libc_compat` 的 Rust 函数。

`std::io::pipe()` 所需的 `pipe2(O_CLOEXEC)` 由 `ax-posix-api::sys_pipe2` 实现，两端及其描述符标志在 fd 表锁内一起安装；容量不足时回收首个槽位，输出数组保持不变。`FileDescriptor` 保存每个 fd 独立的关闭标志，`F_GETFD`、`F_SETFD` 和复制操作读取或更新该状态。目前管道仅支持阻塞字节流和 `O_CLOEXEC`，非阻塞、packet、notification 模式不会被静默接受。

### 1.2 内核专用能力

调度策略、CPU 拓扑、亲和性、IPI、IRQ、WaitQueue、内核定时器、页表、显示硬件和异常恢复使用明确的 `ax_std::os::arceos` 入口。普通 std 线程仍由 ArceOS 的 pthread 实现创建任务，可以与这些 OS 能力共同用于测试；只有需要定制任务资源或生命周期的用例才直接创建内核任务。

`task/pi_mutex.rs` 和 `lockdep/baseline.rs` 保留 OS `Mutex`，因为 PI 捐赠与内核 lockdep 不是 `std::sync::Mutex` 的契约。`task/stack_guard_page.rs` 用运行时 `thread::builder().spawn()` 创建被测内核栈，在另一核创建并迁移到串口所有者核，排空输出并屏蔽本地 IRQ 后触发保护页。`task/scheduler_irq_window.rs` 用带亲和性的内核任务建立排队工作，并让 FIFO 控制器持有准备阶段，避免依赖每个 Fair 任务先取得一次时间片。该功能随四架构 `general` 批次运行，覆盖非 current 任务的亲和性更新和 IRQ 返回的分批调度窗口。`task/pi_mutex.rs` 在 owner 线程内部发布内核 `ThreadId`，不把标准库 `ThreadId` 的数值当作内核标识。`task-pi-mutex` 保留 3 核以上的 SMP 交接、CPU 1 亲和性检查和混合 PI 锁重排场景；`task-pi-mutex-single` 在单核上以等待队列握手验证低优先级持锁者收到高优先级等待者的 PI 提升、释放交接、优先级回落、再次获取和双方退出。

CPU 拓扑测试通过 `cpu_topology_len()` 获取运行时 CPU 数；`std::thread::available_parallelism()` 表达调用者可用并行度，不能代替内核拓扑。`suite.toml` 的 `min_cpus` 声明成员所需在线核数，宿主按构建配置的 CPU 数过滤不支持的成员：plan 将其列入 `skipped` 且不计入逻辑项，默认运行不启动不支持的批次，显式选择不支持的成员直接报错。被选中的成员在目标启动时恢复在线核数断言，实际核数不足即失败。`RunnerTaskState` 在每项任务测试后恢复原亲和性和调度策略，防止用例互相影响。

四架构的共享构建输入使用 320 KiB 任务栈和 5 毫秒 tick，覆盖公共配置到真实 runtime 的非默认参数链。`task-yield` 在创建和等待内核任务时检查 API 与 runtime 的栈参数一致，`cpu-capacity` 检查 HAL、运行时拓扑和编译容量的关系；既有调度时钟用例继续验证真实中断和任务计时。验证 fs 与无 fs 时使用相同线程用例，仅切换所需文件系统能力，避免另建参数实例测试。

## 2. 运行与判定

所有 ArceOS 构建和运行通过 `cargo xtask` 进行。Cargo feature、`suite.toml`、生成的 `SELECTED_TESTS` 和构建配置共同决定实际执行内容，不能用缺少运行时的空函数返回成功。

### 2.1 选择用例

`suite.toml` 顶部的 `run_order` 决定默认启动顺序，下面用 `[batches.general]`、`[[batches.general.tests]]` 等具名表登记各项功能。组定义的摆放位置不影响启动顺序，组内测试声明顺序决定执行顺序；批次的架构限制由成员继承，成员可进一步收窄。Cargo只维护单项feature及依赖，不再登记聚合成员。 `run_order` 必须包含每个已登记批次且仅出现一次，未知、重复或遗漏批次会报错。默认运行 `general`、隔离设备/全局状态和三项终止式诊断。NVMe与iTCO通过 `x86-devices` 共享Q35/UEFI启动，panic、lockdep、栈保护各自启动。

`--list` 按 `run_order` 展开批次和成员，标注每批一次启动及测试数量；`--test-case` 可以选择单项或复合批次，默认顺序由 `run_order` 决定。每个功能仍输出独立结果。原Rust批次选择 `--test-case all` 改为 `--test-case general`，没有兼容别名；C套件的all保持原义。单项优先使用自身专用QEMU配置，否则继承批次runtime并回退至通用配置。

```bash
cargo xtask arceos test qemu --test-group rust --arch riscv64 --list
cargo xtask arceos test qemu --test-group rust --arch riscv64 --plan
cargo xtask arceos test qemu --test-group rust --arch riscv64
cargo xtask arceos test qemu --test-group rust --arch riscv64 --test-case general
cargo xtask arceos test qemu --test-group rust --arch riscv64 --test-case task-mutex
```

`--plan` 只读取声明与配置，输出逻辑项、执行次数、实际feature组合、构建身份、启动次数、运行检查、宿主辅助设施及按拓扑跳过的成员，不构建镜像或启动目标。以各架构计划输出的 `planned_boots` 为准。CI另保留RISC-V宿主CPU0绑定的IPI专项。JSON可重定向至 `target/` 等已忽略目录，输出不是源码。测试通过仍要求对应成功标志和外层退出码。

`task-priority` 在同一CPU竞争并核对Fair权重的完成顺序；`task-rt-policy` 包含两个已就绪RR线程不主动yield的轮转检查；`task-yield` 强制两线程的真实FP状态重叠后比较硬件寄存器；`task-yield-contention` 要求至少两核，验证持有 raw 自旋锁时其余获取路径失败后能正常释放。`memtest` 验证单核可执行的对齐分配与失败恢复；`mem-smp` 要求至少两核，验证多核并行分配与跨核释放。`mem-stage1-transition` 同时检查远端写保护、TLB失效、重映射和未映射页故障恢复。网络组 `net-http` 在同一次启动验证真实HTTP与UDP往返。UDP临时端口及固定5555端口均发送两个不同数据报，核对回显来源、长度和二进制内容；POSIX poll等待读写事件、非阻塞收发，3秒期限到达即失败，不用send_to返回长度冒充送达。四架构原QEMU配置显式启用通用host_udp_echo夹具，与HTTP使用相同端口号的不同传输协议；退出或失败时停止回显线程并释放端口。该用例不声称DNS覆盖。

`task-rt-policy` 还验证应用层 `ax_std::thread::Builder::policy` 经 `ax_spawn_with_policy`
传递创建策略：CPU1 上两个 RR 50 线程使用非默认 10 ms quantum，准备完成后不主动
yield，必须都取得运行机会，并校验 `base_policy()` 与传入策略一致。已有策略拒绝、
affinity、FIFO 抢占与 runtime 级 quantum 精确计账和运行中更新实验仍保留。

定向验收使用既有 case，不增加独立启动：

```bash
cargo xtask arceos test qemu --test-group rust --arch aarch64 --test-case task-rt-policy
```

通过时应看到 `RR_APP_ROTATION`（`SEEN=3`、`FAILED=false`）、
`ARCEOS_TEST_END feature=task-rt-policy` 的 `status=pass`、整批成功标记及外层退出码 0。
这些日志以线程状态断言为前提，不是延迟基准；构建失败、panic 或超时均不能算通过。

同一 case 的 `task/rt_policy/stress.rs` 继续在 CPU1 上运行 FIFO80 周期任务与两名
RR50、10 ms quantum 的持续竞争者：默认仅运行 20 个 `10 ms` 周期（200 ms 短窗口）以验证
两名 RR 在干扰下均有进度且重复轮转，不计算或打印分位延迟统计。
设置编译期开关 `RT_STRESS_STATS=1`（或 `true`）时扩展为 200 个绝对周期 release 采样并输出
`RT_STRESS_QEMU`（含 `samples`、`p50_ns`/`p95_ns`/`p99_ns`/`max_ns`、响应超过周期的
`deadline_misses`、`already_due` 补赶计数及 `rr_turns_*`/`rr_blocks_*`）；设置编译期开关
`RT_STRESS_PRINT_SAMPLES=1`（或 `true`）时隐含启用 200 周期统计并额外输出 200 条
`RT_STRESS_SAMPLE` 原始样本（`index`、`delay_ns`、`response_ns`、`already_due`）供复算。
时延与 miss 属于 QEMU 客体时钟观测，不设微秒级通过门槛，也不代表实体板实时性能。

设置编译期开关 `RT_STRESS_COMPARISON=1`（或 `true`）时启用 `task/rt_policy/comparison.rs`
的 Fair/FIFO 对照实验（同时启用 `stress.rs` 的 200 周期 `RT_STRESS_QEMU` 统计）；它不改变
`suite.toml` 的批次、成员登记与默认启动数。对照实验额外读取三个独立编译期变量（均不与
`RT_STRESS_PRINT_SAMPLES` 冲突）：`RT_STRESS_SAMPLES`（每轮样本数，正整数且 `<= 10000`，
默认 `20`）、`RT_STRESS_REPEATS`（重复轮次，正整数且 `<= 10`，默认 `1`，按奇偶轮交替
`Fair`/`FIFO` 顺序）、`RT_STRESS_LOADS`（逗号分隔的 CPU1 `Fair` nice 0 背景线程数，每项
`<= 8`，默认 `0,1,8`）。启用后输出配置行 `RT_STRESS_COMPARISON_CONFIG`、每轮汇总行
`RT_STRESS_COMPARISON`（`policy`、`load`、`repetition`、`status`、`expected`、`completed`、
`deadline_misses`、`already_due`、`background_progress`、`p50_ns`/`p95_ns`/`p99_ns`/`max_ns`）
及逐样本行 `RT_STRESS_COMPARISON_SAMPLE`（`policy`、`load`、`repetition`、`index`、
`release_ns`、`delay_ns`、`response_ns`、`already_due`）。

启用示例（也可在构建配置的 `[env]` 中设置对应键值）：

```bash
RT_STRESS_COMPARISON=1 RT_STRESS_SAMPLES=20 RT_STRESS_REPEATS=1 RT_STRESS_LOADS=0,1,8 \
  cargo xtask arceos test qemu --test-group rust --arch aarch64 --test-case task-rt-policy
```

### 2.2 回归证据

`runner.rs` 为每项测试输出 `ARCEOS_TEST_BEGIN` 和 `ARCEOS_TEST_END`，全部成功后输出 `ArceOS test suite run OK!`。测试失败或 panic 必须传播为最外层 `xtask` 的非零退出码，预期异常和 lockdep 检测则使用发现器配置的专用判定规则。panic仅接受本用例预期正文、panic回溯及符号/行号；终止式诊断可能在普通BEGIN送出前结束，按专用诊断和外层PASS验收。

`lockdep/baseline.rs` 的双线程自旋锁测试在释放 A、B 后才发布完成阶段，并在发布前检查两把锁已释放。工作线程持有 A、B 时提前通知，不能保证另一线程取得 B 后也能取得 A；恢复该错误顺序时，前置断言会确定性失败。

`net-unix-path` 在真实任务运行时中验证 Unix socket 的路径绑定和连接：命名空间夹具
明确检查可阻塞上下文并执行睡眠，再验证连接、地址、接收来源及关闭后抽象名称重绑定。
地址状态若由禁止抢占的自旋锁保护，命名空间入口会确定性失败；测试不能用宿主空运行时替代。
该用例独占一次性命名空间注册，因此作为独立内核运行，不与 `general` 中的真实文件系统提供者混用。
它保护网络层的阻塞契约，实际文件系统与系统调用兼容性仍需 Starry 回归或板端测试。

```bash
cargo xtask arceos test qemu --test-group rust --arch aarch64 --test-case net-unix-path
```

## 3. 其他测试入口

`tests/system/arceos` 还包含直接验证 C ABI 和硬件行为的测试。选择 std 是为了覆盖实际调用边界，不应删除这些入口的独立职责。

### 3.1 C 接口

`../c` 通过 `ax-libc` 静态库验证 malloc、pthread、时间、管道、epoll 和 socket 的 C/POSIX 语义。它与 Rust std suite 覆盖不同的消费者入口，继续保留 C harness 和 `ARCEOS_C_TEST_*` 判定。

### 3.2 平台与板卡

非对齐异常表恢复由[CPU套件](../cpu/README.md)的unaligned-fixup成员执行，通过`--test-group cpu --test-case unaligned-fixup`选择。`../../board/orangepi-5-plus/kernel`批次复用Rust suite的`task-ipi`实现及逐远端CPU应答，与CPU库PMU/cpufreq同启动。[SG2002 USB示例](../../../../../apps/arceos/sg2002-usb-msc/README.md)已归入apps，保留手动应用与原ktest板测入口，共用USB/IRQ/传输实现；其纯逻辑单元测试不能替代实体板卡验收。


## 4. 后续维护规范

### 4.1 文件职责与执行顺序

| 文件 | 维护内容 |
| --- | --- |
| suite.toml | 唯一启动顺序run_order；各批次按tests登记ID、名称、入口、分类、架构及可选min_cpus |
| common/rust/Cargo.toml | 单项feature与依赖；不复制general等批次的成员集合 |
| common/rust/build.rs、common/rust/src/suite.rs | 从同一清单生成目标函数绑定；不手写第二份测试表 |
| common/rust/src/<功能模块> | 真正测试实现与断言 |
| common/rust/src/runner.rs | 顺序执行、逐项结果、任务身份/亲和性/调度策略恢复、整批完成 |
| qemu-*.toml、cases/<配置>/ | 默认及专属运行环境、输出匹配、宿主夹具 |
| tools/axbuild/src/test/normal/arceos/rust_suite/ | 宿主登记读取、选择、list/plan及专用判定 |

run_order中每个批次必须恰好出现一次，组定义在文件中的位置不改变启动顺序；tests的声明顺序就是批内执行顺序。一个普通批次启动一次；单项继承对应运行配置，存在自身fixture时优先使用它。不能把逻辑测试项数当作启动次数。

### 4.2 添加与修改

1. 先明确本项目要保护的行为、错误实现及已有覆盖，优先扩展既有完整功能测试。
2. 在src中实现普通函数，返回TestResult；成功Ok，失败Err或assert/panic。使用真实Rust std覆盖std/POSIX调用链，不用mini-std或宿主fake runtime替代目标行为。
3. 增加单项Cargo feature、lib模块声明及suite.toml登记；entry指向真实实现。ID全清单唯一，测试arches不能超出其批次arches。不在SELECTED_TESTS或Cargo中再维护聚合成员。
4. 优先加入运行条件兼容的现有批次；新增批次须补run_order，声明必要架构、features或runtime配置。预期panic、lockdep、栈保护保持独立启动和专用判定。
5. 使用--list/--plan确认选择、架构、features和启动数，运行单项及完整所属批次；需要跨架构能力时覆盖相应架构。不能通过不登记、空函数或成功正则放宽制造通过。

普通测试由runner逐项调用；Err或panic中止正常流程，全部返回成功后才输出ArceOS test suite run OK!。宿主普通配置等待整批标记，并匹配panic/ARCEOS_TEST_FAIL；目前不逐条解析END核对ID与数量。每项自身仍必须有有效断言，runner不能替代功能判定。成员内禁止process::exit或捕获失败后返回Ok。

改变线程亲和性或调度策略时保留RunnerTaskState恢复。后台线程、IRQ、设备、命名空间及其他全局资源由用例自己完成清理，不能假设runner会恢复所有状态。需要独占一次性注册的功能保持自己的runtime。

### 4.3 删除、合并与运行配置

删除前证明已有测试承接独特失败信号；同时检查清单、feature、lib声明、函数、专属依赖/夹具、别名和文档。空批次及run_order项一起移除。板端IPI等消费者仍使用的功能不能直接删除。

合并批次必须确认构建feature、硬件、运行时和退出契约兼容，并实跑合批；函数删除只记负载减少，只有整个独立目标取消才记启动减少。记录前后选择、顺序、构建身份、启动数及通过情况。

普通成功标记只在全体通过后输出；预期诊断只接受该功能的指定证据。host_pcm_waveform、host_http_server、serial-rx等宿主夹具是实际判定的一部分，不因客体输出成功而跳过。--plan默认只写stdout，需要JSON文件时保存到已忽略的target目录。

### 4.4 验收

```bash
cargo xtask arceos test qemu --arch riscv64 --test-group rust --list
cargo xtask arceos test qemu --arch riscv64 --test-group rust --plan
cargo xtask arceos test qemu --arch riscv64 --test-group rust --test-case task-mutex
cargo xtask arceos test qemu --arch riscv64 --test-group rust --test-case general
```

根据实际改动运行cargo fmt、受影响cargo xtask clippy、相关架构QEMU及共享板端消费者。错误修复须保留错误实现失败、修复后通过的命令和日志；宿主执行机制用合成配置验证发现/选择/失败传播，不镜像固定生产清单。新增功能是否接入CI与是否保留实现分别说明，不默认偷偷新增启动。

## 板端复用与新增测试

OrangePi的kernel批次由`../../board/orangepi-5-plus/suite.toml`登记，复用同一标准库入口及runner，顺序执行CPU库PMU、原task-ipi和CPU库cpufreq。board-cpu-tests为可选依赖接入feature；该批次所需features取并集，选中调用由AX_BOARD_TEST_SUITE/BATCH/CASES决定并参与构建身份。CPU unit入口仅在正常返回后转Ok，原IPI Result和RunnerTaskState恢复保留，最终等待整批BOARD_BATCH_OK。未选择板批次时仍按本目录suite.toml生成QEMU调用，默认QEMU矩阵不加入板成员。

新增测试必须先遵守[启动复用约束](../../../../../.agents/skills/test-quality/SKILL.md#36-优先复用启动)，检查能否加入已有批次；不能只因feature不同就新增启动。整批启用所需feature并集，单项诊断只执行所选函数。确需独立启动时记录具体不兼容/判定原因，并更新测试数、批次数与启动预算。板端增改方法见[OrangePi README](../../board/orangepi-5-plus/README.md)。
