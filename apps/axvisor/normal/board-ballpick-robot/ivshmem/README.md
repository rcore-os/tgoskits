# BallPick-Robot Ubuntu 与 Zephyr IVSHMEM 带宽测试

Ubuntu 从 eMMC 上现有的 `/guest/rootfs-aarch64-orangepi-jammy-0.img` 启动。
AxVisor 将根盘作为只读 Virtual I/O（VirtIO）块设备提供给 Ubuntu。
AxVisor 自动启动 Ubuntu 和 Zephyr。先确认 Zephyr 就绪，在 Ubuntu 发起测速，完成后回到 Zephyr 查看回显结果。
Ubuntu 的启动脚本使用根盘中预装的 `mawk` 逐行处理测速输出。

## 板端前置条件

测试开始前，板卡 eMMC 上已有以下文件。

```text
/guest/ivshmem/robot-benchmark/
├── linux/Image
└── zephyr/
    ├── zephyr.bin
    └── zephyr.dtb
```

现有根盘 `/guest/rootfs-aarch64-orangepi-jammy-0.img` 内已有以下文件。

```text
/guest-tests/ivshmem/
├── ivshmem.ko
├── ivshmem-linux-bench
└── run.sh
```

Ubuntu 内核须内建 `VIRTIO_MMIO`、`VIRTIO_BLK` 和 `EXT4_FS`。
`Image` 与 `ivshmem.ko` 须来自同一次内核构建，镜像内的 `run.sh` 可从本目录取得。

## 测试步骤

1. 在开发主机进入 `tgoskits` 目录，执行以下命令编译并启动 AxVisor。

   ```sh
   cargo xtask axvisor board \
     --config apps/axvisor/normal/board-ballpick-robot/ivshmem/build-aarch64-unknown-none-softfloat.toml \
     --board-config apps/axvisor/normal/board-ballpick-robot/ivshmem/uboot-shell.toml \
     --board-type BallPick-Robot
   ```

2. 看到 `axvisor:/$` 后，进入 Zephyr 串口，确认显示 `IVSHMEM Zephyr waiting for Ubuntu`。

   ```text
   vm console 2
   ```

3. 按 `Ctrl+X`，松开后按 `h` 返回 AxVisor。进入 Ubuntu，等待串口自动登录到 root Shell。

   ```text
   vm console 1
   ```

4. 在 Ubuntu 执行以下命令开始测速。脚本自动准备环境并加载驱动。
   记录四档平均写入和读回速率，确认 `verified_chunks=400` 和
   `BALLPICK_IVSHMEM_BANDWIDTH=PASS`，等待返回 Ubuntu Shell。

   ```sh
   sh /guest-tests/ivshmem/run.sh
   ```

5. 按 `Ctrl+X`，松开后按 `h` 返回 AxVisor，再进入 Zephyr 串口。
   查看累计回显 100、200、300、400 块的进度及
   `IVSHMEM Zephyr benchmark echo pass bytes=1232076800 chunks=400 mode=roundtrip`。

   ```text
   vm console 2
   ```

6. 按 `Ctrl+X`，松开后按 `h` 返回 AxVisor。再按 `Ctrl+A`，松开后按 `x`，
   退出串口会话并释放板卡。

Ubuntu 通过 `/sbin/init` 启动。本用例通过 `systemd.mask=` 在本次启动中禁用名称解析、
主机名管理、系统活动统计和内核启动日志落盘服务。根盘以只读方式挂载。

256 KiB、512 KiB、1 MiB 和 10 MiB 各执行 100 轮。Ubuntu 分别测量成功写入
和成功读回的耗时，全部回传数据均做逐字校验。原始基准数值按 MiB/s 计算，
脚本换算后显示十进制 MB/s 与 Gbps。四档的平均读写速率都须达到 1 Gbps。

## 产物来源与复现记录

2026-12-10 在 BallPick-Robot 上通过的六个文件归档为
`2026-12-11-ballpick-ivshmem-assets.tar.gz`，可向板卡维护者获取。
归档的 SHA-256 为
`26e5138da60459ee01a238de07b3426f6216e5abe4c2e9e2314fe280fe1a884d`。
Linux 内核、模块和基准程序来自该板已验证的 `7.1.0-rc2-ivshmem+` 配套构建。
归档内的 `SHA256SUMS` 对应以下实测文件。归档的 `emmc/` 对应
`/guest/ivshmem/robot-benchmark/`，`ubuntu/` 对应 `jammy-0.img` 的根目录。

```text
e4d3e480a37981467fb67821203173ad9ae80a5dd17b6f757f19c4f1f554e4b4  emmc/linux/Image
4aa0acaf1c213859fc5d9deb3ef8414bb2fef788bc786c20f1caa7cea8788ef9  emmc/zephyr/zephyr.bin
c69d71602c86860516c53a9f4565ef039de32efd155db06bf3a72232b5ed5a05  emmc/zephyr/zephyr.dtb
89e7e8baaeb49868d481f09fe40f1d031ad9573b39576700bc5e9dd06118cdb8  ubuntu/guest-tests/ivshmem/ivshmem-linux-bench
104689caf1643a2aa3f2d1c73c6458c5530d7b595db88fe8b6b7fad17da17960  ubuntu/guest-tests/ivshmem/ivshmem.ko
916a0d0b44802e4e02321eb0b97df23f14fdd183184fa37ee16bf2b0e618025f  ubuntu/guest-tests/ivshmem/run.sh
```

需要重建 Zephyr 回显固件时，使用 Zephyr 源码
`30bef2a126198f73ecc1f8a90590579e03379b18`，按该版本的 west 清单准备模块。
实测固件使用 AArch64 Zephyr SDK 的 `aarch64-zephyr-elf` 工具链（GCC 14.3.0）。
`build-zephyr.sh` 会在临时目录应用本用例的补丁，生成配套的
`zephyr.bin` 和 `zephyr.dtb`。

```sh
export ZEPHYR_BASE=/path/to/zephyr
export ZEPHYR_TOOLCHAIN_VARIANT=cross-compile
export CROSS_COMPILE=/path/to/zephyr-sdk/bin/aarch64-zephyr-elf-
apps/axvisor/normal/board-ballpick-robot/ivshmem/build-zephyr.sh /tmp/ballpick-ivshmem-zephyr
```
