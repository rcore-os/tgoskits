# LTP hackbench nightly benchmark

`qemu-x86_64-benchmark.toml` 在客机中执行 `/usr/bin/ltp-hackbench-run benchmark`。
本目录的 `prebuild.sh` 构建 affinity helper 并安装 runner。
功能 smoke、采样协议和输出标记见 [hackbench 应用说明](../../../../../apps/starry/qemu/ltp-hackbench/README.md)。

```bash
cargo xtask benchmark --os linux --test ltp-hackbench
cargo xtask benchmark --os starry --test ltp-hackbench
```

默认参数沿用基准清单中的 x86_64 架构与 `qemu-x86_64-benchmark.toml`；可用 `--arch`、`--qemu-config` 覆盖。两条命令各启动一个系统，使用相同配置和同源 rootfs 的独立副本，运行结束后丢弃写入。底层 `cargo xtask starry app qemu -t benchmark/qemu/ltp-hackbench` 仍保留为单端协议诊断入口。

## 2026-12-11 验证

在 `dev dec1a7f9573` 上使用 QEMU 11.1.1、x86_64 MTTCG、4 vCPU、512 MiB
和 LTP 20260529。默认 `groups=1`、`loops=1000`、`rounds=5`，
完成 4 次预热和 20 个正式样本，4 组结果均已输出，xtask 退出码为 0。

| 模式 | 1 vCPU 中位耗时（秒） | 4 vCPU 中位耗时（秒） |
| --- | ---: | ---: |
| 进程 | 26.143 | 11.719 |
| 线程 | 12.099 | 6.267 |

这些耗时对应本次 QEMU 运行。结果表明默认工作负载完整结束。
