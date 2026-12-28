# compile-sim-bench nightly benchmark

编译模拟的源码、构建脚本、Linux 初始化脚本和性能配置均在本目录维护。
`qemu-x86_64-benchmark.toml` 选择 `--benchmark` 模式。
[功能测试](../../../../apps/starry/qemu/compile-sim-bench/README.md) 使用独立的 smoke 配置，通过相对链接复用这些文件。
`qemu-x86_64-ltp-hackbench.toml` 仅用于手动诊断同一根文件系统上的 LTP 负载。

通过统一性能入口运行当前 nightly 用例：

```bash
cargo xtask bench --os starry --test compile-sim
```

默认参数沿用基准清单中的 x86_64 架构与 `qemu-x86_64-benchmark.toml`；正式采样仅允许这组架构和配置。`--os starry` 先在同配置、同一 rootfs 上运行真实 Linux，再只改启动镜像运行 StarryOS 并丢弃写入；`--os linux` 仅用于单独排查 Linux 端，不产生正式配对结果。底层 `cargo xtask starry app qemu -t benchmark/qemu/compile-sim-bench` 仍保留为单端协议诊断入口。
