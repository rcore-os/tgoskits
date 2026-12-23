# StarryOS 内层 QEMU 的 KVM 与 TCG 对照

比较同一台 StarryOS 里运行原版 QEMU 6.2 的端到端耗时。先按
[nested-qemu](../../../../apps/starry/nested-qemu/README.md) 准备硬件环境、QEMU 目录、
FreeRTOS 源码和 BusyBox 磁盘。仅在可信实验环境运行。

## 1. 运行方法

从仓库根目录调用 [run.sh](run.sh)，每次只测一种负载。基准复用应用的
[构建脚本](../../../../apps/starry/nested-qemu/kvm/run.sh) 和
[客机检查](../../../../apps/starry/nested-qemu/kvm/qemu.c)。

### 1.1 短负载

100 万次队列传递用于观察启动和退出开销。两种模式固定使用相同固件、单 vCPU、
486 CPU 模型和 8 MiB 内存。

```bash
QUEUE_ROUNDS=1000000 bash benchmarks/starry/qemu/nested-qemu/run.sh \
    /tmp/qemu62 /tmp/freertos.tar.gz "$TGOS_IMAGE_DOWNLOAD_DIR/rootfs-x86_64-busybox.img.tar.xz"
```

先确认日志中的循环次数为 1000000，并保留固件摘要，避免把不同负载混在一起比较。

### 1.2 长负载

下面的命令显式设置默认的 1000 万次队列传递。除循环次数外保持配置相同，单独记录两类负载的结果。

```bash
QUEUE_ROUNDS=10000000 bash benchmarks/starry/qemu/nested-qemu/run.sh \
    /tmp/qemu62 /tmp/freertos.tar.gz "$TGOS_IMAGE_DOWNLOAD_DIR/rootfs-x86_64-busybox.img.tar.xz"
```

两次运行的 `guest.bin` 摘要应不同，两种负载使用的 `qemu-system-x86_64` 摘要应相同。

## 2. 数据判定

[measure.c](measure.c) 用 `CLOCK_MONOTONIC` 计时，包含建立管道、创建进程、启动客机、
等待退出和校验结果，不含外层启动与固件构建。每轮都要求客机恰好输出 `FQK`，
QEMU 退出值为 85。任何样本失败都会中止，不能丢弃坏样本后计算加速比。

每种模式先预热一次，`sample=0` 不计入统计。之后交替顺序各跑五次，输出每轮微秒数，
`median_us` 给出两个中位数，`speedup` 等于 TCG 中位数除以 KVM 中位数。
`NESTED_BENCH_PASSED` 只代表采样及校验完成。比较性能时同时保留短、长负载的全部样本、
固件摘要、QEMU 版本、宿主配置及内核提交。
