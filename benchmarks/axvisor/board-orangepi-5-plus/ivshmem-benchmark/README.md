# Orange Pi 5 Plus Linux 与 Zephyr ivshmem 往返基准

VM 1 的 Linux 在 VM 2 的 Zephyr 就绪后发起请求。两端在 `ivshmem-pci` 的 Write-Back 消息通道中用描述符发布载荷，两个方向各用自己的共享窗口。四档为 256 KiB、512 KiB、1 MiB 和 10 MiB，每档 100 轮。Zephyr 先在 `ivshmem_read_shared()` 回调中复制整块请求，归还请求方向的共享槽，再通过 `ivshmem_write_shared()` 原样回传。Linux 每轮生成不同数据，收回后逐字节核对，再发下一轮。 [Linux 发起端](../../../../apps/linux/ivshmem/benchmark/main.c) · [Zephyr 回显端](../../../../apps/zephyr/ivshmem/samples/benchmark/src/main.c)

`sendBandwidth` 是 Linux 成功写入共享区并发布描述符的平均速率。`receiveBandwidth` 是 Linux 成功取出描述符、在共享区全量扫描并归还共享槽的平均速率。Linux 在同一读取回调中完成逐字节比对并从接收时间扣除比对区间。两项速率使用同一单调时钟，按各档 100 次成功操作的速率取算术平均。载荷准备、空轮询、等待 Zephyr 回传和控制帧都在计时区间之外。日志沿用 `MB/s` 字样供 CI 解析，实际以 MiB/s 计算。`testTime` 是每档轮数，`datasize` 是单个方向一轮传输的字节数。

## 1. 镜像输入和启动

在 tgosimages 构建机上用 `scripts/apps/ivshmem-board-artifacts.sh` 从同一 TGOSKits 提交生成 Linux 和 Zephyr 产物。传入目标 AArch64 Linux 的构建目录和 BusyBox。Linux `Image` 与 `ivshmem.ko` 来自同一 Linux 构建目录。Linux 用户态通过公共 C 接口使用 WB 模块映射 BAR2。两端用 prepared 载荷构建，正式迭代数为 100。 [tgosimages 构建入口](https://github.com/rcore-os/tgosimages/blob/main/scripts/apps/ivshmem-board-artifacts.sh)

解开 `orangepi.tar.xz` 后，在 `ivshmem-rk3588/` 运行 `sha256sum -c SHA256SUMS`。板卡宿主从 `/dev/mmcblk0p2` 的 ext4 根文件系统启动，运行时使用下面的文件布局。部署时整套替换测试所用的 benchmark 子树，保持四个文件来自同一次构建。

```text
/guest/ivshmem/benchmark/
├── linux/
│   ├── Image
│   └── initramfs.cpio.gz
└── zephyr/
    ├── zephyr.bin
    └── zephyr.dtb
```

Linux ARM64 Image 的 `text_offset` 为 `0`，入口和装载地址为 `0x4020_0000`。AxVisor 在 `0x4000_0000` 传入生成的设备树，并在 `0x5000_0000` 装载 initramfs。Linux `/init` 核对 `uname -r` 和构建记录，加载 `ivshmem.ko` 并检查字符设备，再启动 `/usr/bin/ivshmem-linux-bench`。 [Linux VM 配置](./guest-linux.toml) · [Linux 初始化脚本](./linux-init.sh)

Zephyr 的入口和装载地址为 `0x4000_0000`，runtime DTB 地址为 `0x4700_0000`。打包的 Zephyr DTB 省略由 AxVisor 安装的 PCI bridge。两端使用默认 Write-Back 策略和 64 MiB BAR2，启动或映射失败会导致本轮失败。 [Zephyr VM 配置](./guest-zephyr.toml)

## 2. 验收

在配套产物就绪的板卡测试环境执行：

```sh
cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

Linux 校验完 400 块载荷后发出结束帧，消费 Zephyr 的最终确认后关闭会话。Zephyr 核对实际回传计数，在限时内观察到 Linux 关闭会话后才报告成功。运行器按顺序检查四档带宽、Linux 发送和接收的计数及正常退出，然后切到 VM 2 检查回显端的完成标记。 [成功与失败判据](./board-orangepi-5-plus-ivshmem-benchmark.toml)

```text
AXVISOR_IVSHMEM_BENCH_MODE=roundtrip
AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=roundtrip cases=4 testTime=100 sent_bytes=1232076800 received_bytes=1232076800 verified_chunks=400
IVSHMEM_LINUX_INIT BENCHMARK_EXIT=0 stable=idle
IVSHMEM Zephyr benchmark echo pass bytes=1232076800 chunks=400 mode=roundtrip
```

CI 将新带宽记在 `ivshmem-roundtrip/linux-send/` 和 `ivshmem-roundtrip/linux-receive/` 序列。历史的 StarryOS 和 Linux 单向测例衡量的是 Zephyr 写入和对端接收校验，保留原始口径。 [CI 带宽报告](../../../../scripts/test/ci_perf_report.py)
