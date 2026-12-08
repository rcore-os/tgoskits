# Orange Pi 5 Plus Linux 与 Zephyr ivshmem 往返基准

VM 1 的 Linux 在 VM 2 的 Zephyr 就绪后发起请求。两端在 `ivshmem-pci` 的 Write-Back 消息通道中用描述符发布载荷，两个方向各用自己的共享窗口和单个在途槽位。四档为 256 KiB、512 KiB、1 MiB 和 10 MiB，每档 100 轮。Linux 用户态以零超时尝试发布和读取，失败尝试不进入成功操作窗口。Zephyr 先在 `ivshmem_read_shared()` 回调中复制整块请求，归还请求方向的共享槽，再通过 `ivshmem_write_shared()` 原样回传。 [Linux 发起端](../../../../apps/linux/ivshmem/benchmark/main.c) · [Zephyr 回显端](../../../../apps/zephyr/ivshmem/samples/benchmark/src/main.c)

Linux 发送 workload 对齐 `vmm-posix-share-memory-main` 的正式 `testBandwidth`：启动时以 `time(NULL)` 播种并初始化一次完整随机源缓冲区，每轮完成后随机修改 0 到 99 处。发送回调实际读取源缓冲区前 `len/4` 个字节，按主代理反汇编证据把 `uint8_t` 零扩展为 `uint32_t` 并写满 `len`；接收时序 workload 每个块读取 128 个 32 位字并按 `uint32_t` 模 2^32 求和，与参考的 `w ADD` 语义一致且没有有符号溢出未定义行为。两个 128 字 workload 直接展开为每条 store 消费一个源字节及 128 项加法表达式，不依赖编译器 unroll，因此在参考测试相同的 `-O0 -g` 下仍保留逐字读写形状；volatile 32 位访问继续防止高优化删除或替换。最终反汇编仍需主代理验收。

`sendBandwidth` 是 Linux 单次成功发布操作的平均速率，窗口包括共享写回和描述符提交。`receiveBandwidth` 是 Linux 单次成功读取操作的平均速率，窗口包括读取协议、接收 workload 和归还共享槽，但不含失败轮询、等待 Zephyr 回传或控制帧。正式速率窗口使用 `gettimeofday` 微秒时钟，与参考 `testBandwidth` 的计量口径一致；`CLOCK_MONOTONIC` 只用于 60 秒超时保护。`gettimeofday` 失败、时间不递增或无法从接收窗口扣除校验时间都会以明确的负 errno 失败退出，不重试掩盖计时错误。两项速率按各档 100 次成功操作取算术平均。日志沿用 `MB/s` 字样供 CI 解析，实际以 MiB/s 计算。`testTime` 是每档轮数，`datasize` 是单个方向一轮传输的字节数。

参考 `bug_sync.c` 的接收路径只对 32 位字求和，没有校验回传载荷。AxVisor 把计时接收扫描得到的模 2^32 字和合并进最终 checksum 诊断，不再额外扫描一遍计算 checksum；计时扫描完成后再做一次 32 位逐字比较，覆盖每个载荷字节。校验和随机扰动在统计窗口之外，且共享指针只在其回调租约内使用。新的参考数据模式不再写 16 字节 sequence marker，因为它会覆盖参考 workload 的前 16 个源字节。轮次顺序由单槽发布/读取的 credit 与 ACK 约束，Linux 全量校验成功后才发下一轮；运行结束仍检查总数并交换 DONE/ACK，Zephyr 仍核对实际回显计数。

## 1. 镜像输入和启动

在 tgosimages 构建机上用 `scripts/apps/ivshmem-board-artifacts.sh` 从同一 TGOSKits 提交生成 Linux 和 Zephyr 产物。传入目标 AArch64 Linux 的构建目录和 BusyBox。Linux `Image` 与 `ivshmem.ko` 来自同一 Linux 构建目录。Linux 用户态通过公共 C 接口使用 WB 模块映射 BAR2。Linux benchmark 翻译单元需匹配参考 `testShmem` 的 `-g` 实际优化设置，只对本 TU 使用 `-O0 -g`，不改变其他内核或模块编译单元。两端仍使用 prepared 往返构建开关来选择共享载荷路径，正式迭代数为 100；该开关不再等同于逐轮写 marker。 [tgosimages 构建入口](https://github.com/rcore-os/tgosimages/blob/main/scripts/apps/ivshmem-board-artifacts.sh)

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

与参考共享内存手册相比，本测例仍通过 AXVISOR IVSHMEM BAR2、Message V1 描述符和 Linux `ivshmem.ko` 传输，而不是 `test_img/testShmem` 的 `shyper` POSIX 共享内存映射。零超时只描述 Linux 用户态对共享载荷接口的尝试方式，不能宣称为彻底 No-IRQ：Linux `read_shared`/`write_shared` 内部仍经由 `record.rs` 的 `ring_peer`，Zephyr 后端仍可能通过 MSI-X 等待并回铃对端。这是 AxVisor IVSHMEM 后端与参考 POSIX 共享内存的实质差异，本测例不扩大修改底层驱动。移植后的用户态 libc 随机数、`gettimeofday` 与输出实现也来自本测例构建镜像，不等同于参考镜像；因此只对齐 workload、128 词块和优化级别，不追求二进制逐指令相同。两端 BAR2 为 Write-Back；Zephyr 多一次本地整块暂存后再回显，Linux 侧增加了参考程序没有的全量回传校验。

参考包中 Zephyr 的默认 rd/wr 流程依赖人工交互，而不是本测例的自动 echo；指南截图对应的预置 Zephyr 版本也无法仅凭当前源码确认其 MSI-X 等待和回铃实现。因此上述后端差异必须由主代理在对应源码、最终镜像和真实板卡运行中继续验收。
