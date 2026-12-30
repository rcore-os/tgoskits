# ArceOS 组件调用与加载延迟基准

`arceos-component-bench` 在 OrangePi 5 Plus 单核 unikernel 上提供两项**独立构建、独立运行**的基准。从仓库根目录通过统一性能入口按需选择一条命令：

```bash
# 五个 ELF 组件动态加载：31 轮，共 155 个样本、15 项中位数（μs）
cargo xtask benchmark --os arceos --test component-load

# 整数接口调用开销：3 项中位数（ns/次）
cargo xtask benchmark --os arceos --test component-call
```

统一入口固定使用 OrangePi 5 Plus 单核默认构建和板卡配置，各运行一次，没有双项联跑模式，也不接受 `--board-config` 或 `--board-type` 覆盖。运行前需要已配置的板卡服务和可用实体板卡，无法自动启动时命令直接失败。它们是真实板卡微基准而不是 `ktest`，因此保留原板卡执行器。需要更换配置、查看主机侧摘要或原始透传时，底层 `tests/benchmarks/arceos/component-bench/run.sh board load` 与 `tests/benchmarks/arceos/component-bench/run.sh board call` 仍保留；缺少模式或使用未知模式时显示用法并以非零状态退出，不构建或申请板卡。

## 1. call：调用延迟

三条路径执行同一 `u64` 操作：

1. `inline`：bin 内联等价实现基线。
2. `direct`：直接跨 crate 调用 lib 中 `#[inline(never)]` 的 `run_operation`。
3. `component`：通过 `ax-crate-interface` 调用同一 `run_operation`，接口包装不做额外抑制，保留发布优化。

每条路径先预热，再执行 31 轮、每轮 100,000 次。每轮按轮换次序运行三条路径，用单调 `Instant` 以纳秒记录整批耗时；每轮先对批耗时配对求差，再按纯整数缩放到 0.001 ns 的每次调用净时间，最后输出 31 轮中位数：

- `component_minus_inline_median_ns_per_call`：`component - inline`
- `direct_minus_inline_median_ns_per_call`：`direct - inline`
- `extra_abstraction_median_ns_per_call`：`component - direct`

负值保留负号，不截断；不输出 cycles。上述数值是每轮先对三条路径的整批耗时配对求差，再除以每批 100,000 次得到每次净调用时间（仅此一次除法），最后取 31 轮中位数；不是对批均值再次除以次数，也不是单次调用分布或尾延迟。三路结果在计时区外校验一致；任一批耗时为 0 即失败，不会输出 `COMPONENT_BENCH_OK`。

## 2. load：五个独立 ELF

`build.rs` 在独立的 Cargo 工作区 `module/` 中，以 `aarch64-unknown-none-softfloat` 编译五个二进制目标。每个目标只有自身的组件逻辑，分别编入相同的 C ABI 包装和私有 4 KiB 分配器。模块均为自包含的 ELF64 小端 AArch64 PIE，不链接 ArceOS、没有动态依赖。构建脚本使用单独的输出目录和链接参数，主程序用 `include_bytes!` 嵌入五个完整 ELF 文件作为只读数据，无需另行部署。

每轮输入为本轮编号 `r` 和 `r + 31`，通过 `black_box` 与跨 ELF 函数指针传入。宿主校验各组件返回的两个实际观测值与输入顺序一致：

- `ax-sched-rr`（`AXRR0001`）：用 `components/runtime/axsched` 的 `RRScheduler<u32, 2>` 和 `RRTask` 创建私有队列与两个任务。首次选出任务一，检查第一次 tick 不过期、第二次过期，放回任务一并选出任务二。返回两次选出的 ID，不接管系统调度，不测上下文切换。
- `ax-timer-list`（`AXTL0001`）：用 `components/runtime/timer_list` 的 `TimerList` 按逆序插入两个事件。把输入当作微秒截止时间，各在截止前 1 ns 验证不能取出、到期时检查时间与事件顺序并执行回调，最后要求列表为空并返回回调记录。直接传入时间值，不等待真实时钟，也不测定时中断。
- `ax-memory-set`（`AXMS0001`）：用 `components/memory/memory_set` 的 `MemorySet::insert_prepared_area` 插入两个互不重叠的两页区间，要求部分重叠的插入准确返回 `AlreadyExists`，验证数量、空隙和两处区间内的 `find`，返回查到的两个标记。只测区间元数据，不创建或操作硬件页表。
- `ax-io`（`AXIO0001`）：用 `components/base/axio` 的 `Cursor<&mut [u8]>` 在模块私有 32 字节缓冲区上通过真实的 `Write`、`Seek`、`Read` 接口写入、定位并回读。把本轮编号 `r` 和 `r + 31` 的小端值分别写到开头与中间，用 `SeekFrom::Current(4)` 跳过间隙、`SeekFrom::End(-4)` 定位到末尾写入两者异或值；逐次核对写入字节数和 `position`、`stream_position`、`stream_len` 偏移，再 `SeekFrom::Start(0)` 复位并 `read_exact` 回读全部 32 字节。只有回读副本和底层缓冲区都与每轮动态输入及间隙哨兵字节一致时才返回输入的组合值，模块不访问文件或设备。
- `ax-cpumask`（`AXCM0001`）：用 `components/arch/cpumask` 的 `CpuMask<64>` 在模块私有的 64 位掩码上验证位设置、集合运算、遍历与清除。把本轮编号 `r` 与 `r + 31` 作为两个不同的动态位下标 `low`、`high`，另取 `low ^ high` 作为第三个位；`set` 核对写入与重复写入时返回的原值，并核对 `len`、`is_empty`、`is_full`、`get`、`first_index`、`next_index`、`last_index`、`prev_index` 的扫描结果。再构造只含 `high` 与第三位的第二个掩码，用 `|`、`&`、`^` 检查并集 3 位、交集仅剩 `high`、对称差为 `low` 与第三位；随后用真实迭代器正向与反向遍历并集，逐项核对升序、降序位序与元素个数。最后清除 `low` 位，要求返回原值为真、计数降为 1 且仅剩 `high`，再从清除后的掩码与并集实际的位推导出两个下标并返回其组合值。模块只操作私有掩码，不读取也不修改任何 CPU 亲和性、调度或系统 CPU 集合。

### 装载与计时边界

本基准仅供单核 ArceOS 运行**随程序编译的可信模块**。模块机器码以内核权限执行；装载器不是沙箱，不接收外部 ELF。只支持当前链接器布局和 ABI，不匹配时拒绝加载，不退回静态调用。每个样本使用同一条单调 `Instant` 时间轴：

1. **起点**：输入准备完毕，从内存中的 ELF 字节重新解析文件头、程序头、`PT_DYNAMIC` 与函数符号。检查架构、四个按 4 KiB 页连续的 `PT_LOAD`、范围、权限和 `GNU_RELRO`。核对组件身份、入口 `component_entry`、`component_initialize` 与 `component_shutdown` 的准确代码地址，以及仅有的两条对应接口槽位的 `R_AARCH64_RELATIVE` 重定位。
2. 用 `ax-mm` 在内核地址空间新建独占的 RW/NX 映射，清零包括 BSS 在内的内存，复制段内容和机器码，按本轮基址重定位接口表。清理代码范围的数据缓存至 PoU，将四段分别设为 R、RX、R、RW，逐页回读权限，再执行指令缓存失效和同步屏障。不请求 RWX 页面。
3. **接口可用**：调用映射内入口，核对其返回的只读接口表地址、组件 ABI 和两个回调指针，记录中间时刻。到此为 `load_us`。
4. **就绪**：调用初始化回调完成对应的实际组件操作，宿主验证返回值后停表。从中间时刻到停表为 `init_us`，从起点到停表为 `us`。

停表后调用模块的销毁回调、解除映射并输出样本。允许复用已释放的虚拟地址，不复用模块状态或解析结果。测量不含构建、固件传输、系统启动、文件 I/O、卸载、串口输出和统计的开销；不主动清空机器的其他缓存。

## 3. 输出与判定

板卡配置只等待所选模式的成功标记。`tools/ci/ci_perf_report.py` 还会校验完整的对应协议，不能混用两个模式的记录。以下数值仅为格式示例。

`call` 只输出调用基准头、三项有符号的每次调用净时间（ns）和 `COMPONENT_BENCH_OK`：

```text
component_bench rounds=31 iterations_per_round=100000 metric=median_paired_batch_mean_per_call_ns
component_minus_inline_median_ns_per_call=4.902
direct_minus_inline_median_ns_per_call=3.675
extra_abstraction_median_ns_per_call=1.224
COMPONENT_BENCH_OK
```

`load` 先按 RR、定时器、区间集合、`ax-io`、`ax-cpumask` 的固定顺序输出五行头；接着输出 31 轮共 155 个样本，第 `r` 轮从上述列表的下标 `(r - 1) % 5` 开始循环一遍；最后按头部顺序每个模块输出三项中位数（共 15 行）和唯一的 `COMPONENT_DYNAMIC_LOAD_OK`：

```text
component_dynamic_load module=ax-sched-rr format=elf64-aarch64 bytes=4256 rounds=31
component_dynamic_load module=ax-timer-list format=elf64-aarch64 bytes=5232 rounds=31
component_dynamic_load module=ax-memory-set format=elf64-aarch64 bytes=10528 rounds=31
component_dynamic_load module=ax-io format=elf64-aarch64 bytes=4216 rounds=31
component_dynamic_load module=ax-cpumask format=elf64-aarch64 bytes=4136 rounds=31
component_dynamic_sample module=ax-sched-rr round=1 load_us=123.456 init_us=0.001 us=123.457 unit=μs base=0x10000 entry=0x114bc relocations=2 ready=1
...
ax_sched_rr_dynamic_load_median_us=123.456 μs
ax_sched_rr_dynamic_init_median_us=0.001 μs
ax_sched_rr_dynamic_load_to_ready_median_us=123.457 μs
ax_timer_list_dynamic_load_median_us=114.023 μs
ax_timer_list_dynamic_init_median_us=0.000 μs
ax_timer_list_dynamic_load_to_ready_median_us=114.023 μs
ax_memory_set_dynamic_load_median_us=121.022 μs
ax_memory_set_dynamic_init_median_us=0.102 μs
ax_memory_set_dynamic_load_to_ready_median_us=121.128 μs
ax_io_dynamic_load_median_us=118.334 μs
ax_io_dynamic_init_median_us=0.087 μs
ax_io_dynamic_load_to_ready_median_us=118.421 μs
ax_cpumask_dynamic_load_median_us=116.204 μs
ax_cpumask_dynamic_init_median_us=0.104 μs
ax_cpumask_dynamic_load_to_ready_median_us=116.308 μs
COMPONENT_DYNAMIC_LOAD_OK
```

每个样本要求装载和总耗时均大于零，初始化耗时允许为零，且 `load_us + init_us = us`。每个模块每列独立按整数纳秒排序，取第 16 小的耗时为中位数，**不相加阶段中位数来估计全程**。只有输出时才用 1000 做整数除法和取余，余数补足三位：`1 ns` 显示为 `0.001 μs`。字段名用 ASCII `us`，单位中的 `μ` 是希腊小写字母 mu（U+03BC）。

报告器校验样本顺序与单位，按整数纳秒复核中位数。`bytes` 表示 ELF 文件长度，不等于映射长度；`base` 和 `entry` 分别是本轮装载基址和运行时入口。

## 4. 构建与运行

从仓库根目录使用项目指定的 nightly 工具链（含 `aarch64-unknown-none-softfloat` 标准库目标）与 ArceOS 交叉编译环境。`load` 使用原构建配置，自动编译和嵌入五个模块；`call-build.toml` 启用 `call-only` feature，只运行整数接口基准，不构建或嵌入这五个 ELF。

```bash
# 只构建 load
cargo xtask arceos build \
  --config tests/benchmarks/arceos/component-bench/build-aarch64-unknown-none-softfloat.toml \
  --smp 1

# 只构建 call
cargo xtask arceos build \
  --config tests/benchmarks/arceos/component-bench/call-build.toml \
  --smp 1

# 宿主机检查真实嵌入 ELF 的解析、复制、重定位、错误处理及统计，不执行 AArch64 代码
cargo test -p arceos-component-bench --no-default-features --lib

# 宿主机单独检查五个模块各自的组件操作（非装载计时）
cargo test --manifest-path tests/benchmarks/arceos/component-bench/module/Cargo.toml --locked --bins
```

主 CI 的 `Workspace / Benchmark host checks` 在相关拉取请求中执行这两个宿主机测试命令。`module/` 是独立工作区，需要显式指定 `--manifest-path`。
基准工作流通过 `cargo xtask benchmark --os arceos --test component-load` 或 `cargo xtask benchmark --os arceos --test component-call` 运行板卡上的 `load` 和 `call`，各自构建所需组件并保留原始协议输出。

### 本地摘要与原始输出

常规测量直接使用上一节的 `component-load` 或 `component-call` 命令，默认已经保持原始协议，不需要再加 `--raw`。若需要在主机侧使用现有过滤与摘要，可执行底层 `run.sh`：不加 `--raw` 时，脚本用 `mktemp` 将完整构建与串口输出保存到本次运行的唯一日志 `target/arceos-component-bench/board.<模式>.XXXXXXXX.log`，不会覆盖旧日志。终端按收到的顺序实时显示构建、板卡分配、U-Boot、内核、ArceOS 启动和诊断，只隐藏基准机器记录、成功标记和样本。判断时先剥掉 `[VM 1] `、`[test_output] ` 行前缀、行尾 CR 和首尾空白再分类；行内提到这些关键字的诊断照常显示。过滤不改变日志。

底层脚本用法为 `run.sh board load [--raw] [args...]` 或 `run.sh board call [--raw] [args...]`。只有紧跟 `load` 或 `call` 的 `--raw` 才切换到透传模式。此时直接执行 `cargo xtask arceos board`，不创建本地日志或生成摘要，便于排查构建或原始串口协议；其他板卡参数追加到命令末尾：

```bash
tests/benchmarks/arceos/component-bench/run.sh board load --raw
tests/benchmarks/arceos/component-bench/run.sh board call --raw
```

默认只在所选模式的日志校验通过后打印 `PASS` 和该模式的中位数摘要，数值固定三位小数。`load` 示例：

```text
ArceOS  /  OrangePi 5 Plus  ·  1 CPU
PASS  5 components  ·  31 rounds  ·  155/155 samples

Dynamic loading  ·  median (μs)
Component      ELF load  Init + check  To ready
-----------------------------------------------
ax-sched-rr     198.334         1.166   199.500
ax-timer-list   211.750         1.459   213.208
ax-memory-set   261.041         2.333   263.375
ax-io           194.833         1.750   196.875
ax-cpumask      194.541         2.041   196.583
log     target/arceos-component-bench/board.load.4Fh2xQ9a.log
```

`call` 示例：

```text
ArceOS  /  OrangePi 5 Plus  ·  1 CPU
PASS  3 call metrics

Call overhead  ·  median (ns/call)
Component - inline  4.902
Direct - inline     3.675
Component - direct  1.224
log     target/arceos-component-bench/board.call.F5q7Na2p.log
```

也可单独复核保存的日志，按实际路径替换示例文件名：

```bash
python3 tools/ci/ci_perf_report.py --summary --mode load \
  --log target/arceos-component-bench/board.load.4Fh2xQ9a.log
python3 tools/ci/ci_perf_report.py --summary --mode call \
  --log target/arceos-component-bench/board.call.F5q7Na2p.log
```

xtask 退出码非零、`tee` 或终端过滤失败、日志未通过校验（含缺样本、缺少成功标记）时都不会打印 `PASS`：脚本向标准错误输出失败原因、日志末尾 10 行（去除 ANSI 控制符）和本次日志路径，并以非零状态退出；`cargo` 失败时优先保留它的退出码。过滤只影响终端显示，唯一日志始终是原始输出；默认模式不改变板端协议、计时、中位数算法或 JSON 指标。

### 底层板卡诊断命令

以下命令直接调用原板卡运行器，仅用于构建、固件或串口协议排查；常规性能测量使用 `cargo xtask benchmark --os arceos --test component-load` 或 `cargo xtask benchmark --os arceos --test component-call`。

```bash
# load
cargo xtask arceos board \
  --config tests/benchmarks/arceos/component-bench/build-aarch64-unknown-none-softfloat.toml \
  --board-config tests/benchmarks/arceos/component-bench/board-orangepi-5-plus.toml \
  --smp 1

# call
cargo xtask arceos board \
  --config tests/benchmarks/arceos/component-bench/call-build.toml \
  --board-config tests/benchmarks/arceos/component-bench/call-board.toml \
  --smp 1
```

板卡构建配置设置 `max_cpu_num = 1`，运行命令同时传入 `--smp 1`，不要求 OrangePi 5 Plus 以 8 核运行。底层脚本启用 `set -euo pipefail`，板卡构建或运行失败时原样向外返回非零状态；统一入口同样向外传播准备、身份核对、运行和清理失败。
