# ArceOS component-call latency benchmark

独立 ArceOS 基准应用（包名 `arceos-component-bench`），测量同一微小、确定性、数据依赖的 `u64` 操作在单核 unikernel 中的跨 crate 调用成本：

1. `inline`：bin 内联等价实现基线。
2. `direct`：直接跨 crate 调用 lib 中 `#[inline(never)]` 的 `run_operation`。
3. `component`：通过 `ax-crate-interface` 调用同一 `run_operation`，接口包装不做额外抑制，保留发布优化。

每条路径先预热，再执行 31 轮、每轮 100,000 次。每轮按轮换次序运行三条路径，用单调 `Instant` 以纳秒记录整批耗时；每轮先对批耗时配对求差，再按纯整数缩放到 0.001 ns 的每次调用净时间，最后输出 31 轮中位数：

- `component_minus_inline_median_ns_per_call`：`component - inline`
- `direct_minus_inline_median_ns_per_call`：`direct - inline`
- `extra_abstraction_median_ns_per_call`：`component - direct`

负值保留负号，不截断；不输出 cycles。上述数值是每轮先对三条路径的整批耗时配对求差，再除以每批 100,000 次得到每次净调用时间（仅此一次除法），最后取 31 轮中位数；不是对批均值再次除以次数，也不是单次调用分布或尾延迟。三路结果在计时区外校验一致；任一批耗时为 0 即失败，不会输出唯一成功标记 `COMPONENT_BENCH_OK`。

## 运行

`run.sh` 仅运行 OrangePi 5 Plus 单核板卡，传入 `board` 即可启动；其后的参数原样传给 `cargo xtask arceos board`。

```bash
# OrangePi 5 Plus 单核板卡
apps/arceos/component-bench/run.sh board
```

等价的单条命令：

```bash
cargo xtask arceos board \
  --config apps/arceos/component-bench/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/arceos/component-bench/board-orangepi-5-plus.toml \
  --smp 1
```

板卡构建配置设置 `max_cpu_num = 1`，运行命令同时传入 `--smp 1`，不要求 OrangePi 5 Plus 以 8 核运行。脚本启用 `set -euo pipefail`，板卡构建或运行失败时原样向外返回非零状态。
