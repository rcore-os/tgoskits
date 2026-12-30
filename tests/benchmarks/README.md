# TGOSKits 性能基准

本目录按系统存放性能测例的源码、负载脚本、构建配置和运行配置。从仓库根目录执行 `cargo xtask benchmark --list`，最后一列是每个用例的实际目录。用 `--plan` 可检查参数和执行顺序，无需占用板卡。

```bash
cargo xtask benchmark --os arceos --test task
cargo xtask benchmark --os axvisor --test task-switch --plan
cargo xtask benchmark --os starry --test compile-sim --plan
```

[入口清单](../../tools/xtask/src/benchmark/catalog.rs) 的 `BENCHMARKS` 定义命令和目录的对应关系。[定时清单](../../.github/ci/checks/benchmarks.toml) 只登记需要自动采样的用例。手工测量和发布规则见[基准验证](../../docs/docs/ci/testing/benchmarks.md)。

## 1. ArceOS 和 AxVisor

ArceOS 直接启动测量程序。AxVisor 需要同时检查宿主的生命周期管理和客户机输出，因此一个用例目录可以包含多个执行端。

### 1.1 ArceOS

`task` 的[调度负载](arceos/scheduler-latency-bench/src/lib.rs) 在单核 QEMU 里运行。[组件基准](arceos/component-bench/) 共用一个运行脚本，`component-load` 构建并装载独立的 [ELF 模块](arceos/component-bench/module/)，`component-call` 测量调用开销。[运行时内存基准](arceos/runtime-memory/) 包含客户机和 Linux 对照脚本。

### 1.2 AxVisor

[axvm 清单](../../components/virtualization/axvm/Cargo.toml) 用 `[[test]].path` 直接注册本目录的宿主测试。通用虚拟机夹具仍由 axvm 的功能测试和性能测试共用。

| 用例 | 各端实现 |
| --- | --- |
| `task-switch` | [宿主断言](axvisor/board-orangepi-5-plus/task-switch/task_switch.rs) 和 [ArceOS 调度测量](axvisor/board-orangepi-5-plus/task-switch/guest/src/lib.rs) |
| `vcpu-perf` | [宿主断言](axvisor/board-orangepi-5-plus/vcpu-perf/vcpu_perf.rs)、[竞争负载](axvisor/board-orangepi-5-plus/vcpu-perf/load.rs) 和 [ArceOS 吞吐测量](axvisor/board-orangepi-5-plus/vcpu-perf/guest/src/main.rs) |
| `ivshmem` | [Linux 发起端](axvisor/board-orangepi-5-plus/ivshmem-benchmark/linux/main.c)、[Zephyr 回显端](axvisor/board-orangepi-5-plus/ivshmem-benchmark/zephyr/src/main.c) 和 [测量协议](axvisor/board-orangepi-5-plus/ivshmem-benchmark/roundtrip.h) |

## 2. Starry 和 Linux

[Starry 用例](starry/) 的两端复用同一份负载。`--os linux` 只运行 Linux，`--os starry` 只运行 StarryOS。CI 在同一任务中先后执行两条命令，按命令折叠日志，校验两端结果后在日志和任务摘要中打印性能对比表。

### 2.1 QEMU 负载

[编译模拟](starry/qemu/compile-sim-bench/)、[hackbench](starry/qemu/ltp-hackbench/) 和 [netstress](starry/qemu/ltp-netstress/) 的源码和预构建脚本只在此处维护。`apps/starry/qemu` 下的功能测试通过相对链接复用它们，保留各自的 smoke 运行配置。另有[块 I/O](starry/block-io-bench/)、[唤醒延迟](starry/wakeup-latency-bench/) 和 [sysbench](starry/sysbench/)。

[短报文回环](starry/qemu/loopback-latency/) 可在 Starry 和 Linux 分别运行，输出 TCP 和 UDP 的往返延迟分位数。[VirtIO 多队列](starry/qemu/virtio-net-mq/) 依赖 Starry 的 `net_queue` 计数器，单独运行两种中断布局。两者均为手动入口，详见[网络验收步骤](../../docs/docs/architecture/net/testing.md)。

### 2.2 实体板负载

[块设备读写](starry/block-rw-bench/)、[网络吞吐](starry/network-throughput/)、[UVC](starry/orangepi-5-plus-uvc/)、[UVC 与 RKNN](starry/orangepi-5-plus-uvc-rknn/) 和 [AKA 网球检测](starry/aka00-tennis-yolo/) 各自管理板端启动脚本和资源。`sysbench-board` 与 QEMU 共用 [sysbench](starry/sysbench/) 目录，按目标选取配置。

手工比较实板性能时，在子 Shell 中为本次测量创建一个临时文件。Linux 成功后写入实际板卡编号，StarryOS 读取并申请同一块板。单独运行任何一端时无需设置 `TG_BENCH_BOARD_ID_FILE`。

```bash
(
  set -e
  TG_BENCH_BOARD_ID_FILE="$(mktemp)"
  export TG_BENCH_BOARD_ID_FILE
  trap 'rm -f -- "$TG_BENCH_BOARD_ID_FILE"' EXIT
  cargo xtask benchmark --os linux --test uvc
  cargo xtask benchmark --os starry --test uvc
)
```
