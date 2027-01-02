# LTP netstress nightly benchmark

这个目录只保存 LTP `netstress` 的 nightly benchmark 变体：`qemu-x86_64-benchmark.toml`
要求 bench 模式，`prebuild.sh`、runner 和 LTP 构建流程随 benchmark 一起自包含，不依赖
`apps/starry` 下的 smoke 用例。功能 smoke 仍位于
`apps/starry/qemu/ltp-netstress`，负载模型和失败判定见该目录的 README。

```bash
cargo xtask benchmark --os linux --test ltp-netstress
cargo xtask benchmark --os starry --test ltp-netstress
```

默认参数沿用基准清单中的 x86_64 架构与 `qemu-x86_64-benchmark.toml`；可用 `--arch`、`--qemu-config` 覆盖。两条命令各启动一个系统，使用相同配置和同源 rootfs 的独立副本，运行结束后丢弃写入。底层 `cargo xtask starry app qemu -t benchmark/qemu/ltp-netstress` 仍保留为单端协议诊断入口。
