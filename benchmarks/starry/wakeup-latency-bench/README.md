# wakeup-latency-bench

这个显式运行的重基准使用同一份用户态 C 源码，对比 Starry、当前 `dev` 和
Linux v7.1 PREEMPT_RT 的任务唤醒延迟分布。它不把完整 QEMU 总时长或一轮
ping-pong 总耗时当作单次唤醒延迟。

## 测量对象

默认分别在 `SCHED_OTHER` 和 `SCHED_FIFO:80` 下运行全部十项场景。其中四项测量唤醒：

- `thread_futex_same_cpu`：同一 CPU 上两个线程的 futex handoff；
- `thread_futex_cross_cpu`：CPU 0 唤醒 CPU 1 上已经 park 的线程；
- `process_futex_cross_cpu`：跨进程、跨 CPU 的共享 futex 唤醒；
- `absolute_timer_same_cpu`：基于 `CLOCK_MONOTONIC` 绝对期限的周期 timer 唤醒。

futex 场景只把 `FUTEX_WAIT` 确实返回“已被唤醒”的样本计入分布。若 producer
在 waiter 进入内核前更新 futex，`EAGAIN` 样本会记入 `not_parked`，不会伪装成
极低延迟。跨 CPU producer 在计时区间外留出 50 us park 窗口；同 CPU 场景改为
显式 `sched_yield()`，让已发布 armed 的 receiver 获得一次完整调度机会并进入
`FUTEX_WAIT`。这样同核 wake 调用链不会被每轮无关的 task deadline 污染。timer
每次执行 `deadline += period`，因此不会把相对 sleep 漂移混入调度延迟。

接收者按序号检查等待条件，容忍 `FUTEX_WAIT` 的虚假唤醒；只由观察到目标序号的最后
一次等待决定样本分类，避免先前一次虚假唤醒把后续 `EAGAIN` 算成有效延迟。预构建的
`tests/handoff-spurious.c` 在 futex 调用边界注入这个交错，验证用户态测量协议。

每个场景输出一行 `WAKEUP_LATENCY_RESULT` JSON，包含：

- `min/mean/stddev/p50/p95/p99/p99.9/max`；
- 实际样本、尝试次数和未 park 次数；
- timer missed deadlines；
- 固定纳秒区间直方图。

`yield.c` 提供两项调度基准，也包含在默认完整运行中。`sched_yield_no_peer` 测量 CPU 0 上没有同级
竞争者时一次 yield 的往返；`sched_yield_handoff` 将两个线程都固定到 CPU 0，测量
发送者发布时间戳并 yield 到接收者取得时间戳的单程延迟。FIFO 比较使用同一优先级
80，后者的反向 yield 不计入当前样本。`baseline.c` 的 `clock_pair`、`getpid`、
`futex_wait_mismatch` 和 `futex_wake_empty` 用于定位公共 syscall 成本，同样包含在默认运行中。

默认预热 1,000 次，futex 测量 20,000 次，timer 测量 10,000 次、周期 1 ms。
`clock_resolution_ns` 与连续两次 raw `SYS_clock_gettime` 的最小开销单独报告，
原始分布不作扣除。需要辅助分析时，单独报告 `p50 - clock_pair_min_ns`，与原始 p50
并列保留；这是取时成本估算，不等于纯调度器执行时间。Linux 与 Starry 都强制走
同一个 syscall ABI，不能让 Linux
的 vDSO 快路径把用户态取时成本伪装成调度收益；metadata 中的
`clock_read=raw_syscall` 用来确认这条测量边界。

## 运行

常规配对测量：

```bash
cargo xtask bench --os starry --test wakeup-latency
```

`--os starry` 默认沿用基准清单中的 x86_64 QEMU 配置，先运行真实 Linux，再运行
StarryOS；可用 `--linux-kernel PATH` 指定已准备的 Linux 内核，或用 `--arch`、
`--qemu-config` 覆盖 QEMU 参数。`--os linux` 只运行 Linux 端，不能替代正式双端对照。
报告保留 Starry 端原始指标名，Linux 端同名指标使用 `linux/` 前缀并在同一 check 中并列展示。

以下命令保留为 Starry 单端的底层诊断入口，排查周期 tick 是否掩盖调度进展缺陷时，可以把主动 CPU 的 scheduler tick 间隔临时拉长到 1 秒：

```bash
AX_SCHEDULER_TICK_MS=1000 \
  cargo xtask starry app qemu -t benchmark/wakeup-latency-bench --arch x86_64
```

`AX_SCHEDULER_TICK_MS` 是编译期毫秒配置，默认值为 10。它只控制 active CPU 的周期
调度唤醒源，不是任务切换延迟上限；Linux 风格的 NOHZ idle 会停止这个周期事件，而
明确的 task deadline 仍由独立的一次性 clockevent 驱动。因此，1 秒配置用于放大“只能
被后续周期 tick 推进”的缺陷，不能用来证明 idle 丢门铃问题不存在。

单场景剖析直接调用二进制；`--policy` 和 `--case` 都是显式选择器，不接受隐式
别名：

```bash
/usr/bin/wakeup-latency-bench \
  --policy other \
  --case thread_futex_same_cpu
```

每个场景分别在策略和亲和性配置完成后、正式 workload 前输出
`WAKEUP_LATENCY_CASE_START`，并在 workload 返回后、排序和报告前输出
`WAKEUP_LATENCY_CASE_DONE`，后跟 `case=<name> policy=<policy>`。单场景 qperf 运行可
用这两个 marker 收窄窗口。

FIFO workload 可能阻止较低优先级的串口 worker 及时输出，因此串口看到 marker 的
时间不一定等于 workload 的开始或结束。使用 qperf 前应验证窗口包含目标调用栈；
marker 窗口为空时只能通过完整采样中的调用栈分析热点，不能将该窗口用于延迟结论。

完整运行只使用唯一的 `WAKEUP_LATENCY_PROFILE_START` 和
`WAKEUP_LATENCY_PROFILE_DONE`。前者位于 metadata、CPU 数量检查和调度策略能力探测
之后，后者位于最后一个场景报告之后。qperf monitor 只消费第一次 start/stop，因此
不能在完整运行中把多组 case marker 当作多个窗口。

Linux 对照必须运行真实 Linux，不能模拟、跳过或引用历史数据。Linux initramfs 必须从本目录的
`main.c`、`baseline.c`、`handoff.c`、`timer.c`、`yield.c`、`stats.c` 使用同一 workload
构建，定义 `BENCH_INIT` 后静态链接为 `/init`。可用 `--linux-kernel PATH` 指定内核；
构建机没有预置内核时需先准备可由 QEMU 启动的真实 Linux 镜像。QEMU 配对保持以下参数一致：

```text
q35,accel=tcg
-cpu max
-smp 2
-m 512M
```

普通 Linux 进程应按 Starry 最终 CPU 容量限制亲和性，必要时使用 `taskset`；相同逻辑 CPU 编号不能保证两侧硬件同构。

面向交叉系统 RT 结论时，Linux 内核使用本地 `~/linux-src` 的 v7.1 提交
`8cd9520d35a6`，并确认 `CONFIG_PREEMPT_RT=y`；缺少该条件时不得把普通内核结果当作
RT 对照。若宿主不允许 `SCHED_FIFO`，基准输出明确的
`WAKEUP_LATENCY_SKIP`，不得把普通策略结果标成 RT 结果。

## 解释边界

QEMU TCG 的虚拟时钟还包含宿主线程调度与翻译开销，不能解释为硬件实时上界。
严格横比只接受同一宿主、同一 QEMU 参数、同一源码、同一 workload 的成对结果。
跨裸机或不同加速模式的数据只用于趋势判断。

FIFO 的相对性能按 `Linux 延迟 / Starry 延迟 × 100%` 计算，分别列出原始和
扣除取时估算后的结果。验收使用至少三轮成对运行的中位数，同时保留各轮原始输出、
内核提交、PREEMPT_RT 配置及镜像校验值；构建和剖析期间的数据不进入性能验收。

`cyclictest`/Linux `timerlat` 测的是 timer deadline 到 RT thread 运行的延迟；本基准
的 `absolute_timer_same_cpu` 与它同类。futex 场景测显式任务 handoff，不应被称为
timer latency。吞吐量、上下文切换次数和 qperf 调用栈是另一组指标，不能替代这里的
尾延迟分布。

该工具不设置与机器绑定的 CI 性能阈值。成功标志只证明测量协议、亲和性、策略切换、
线程/进程生命周期和输出完整；性能回退由同机 A/B 数据判定。
