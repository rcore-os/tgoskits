# BallPick-Robot Ubuntu 与 Zephyr IVSHMEM 带宽测试

Ubuntu 从 eMMC 上现有的 `/guest/rootfs-aarch64-orangepi-jammy-0.img` 启动。
AxVisor 将根盘作为只读 Virtual I/O（VirtIO）块设备提供给 Ubuntu。
AxVisor 自动启动 Ubuntu 和 Zephyr。先确认 Zephyr 就绪，在 Ubuntu 发起测速，完成后回到 Zephyr 查看回显结果。
Ubuntu 的启动脚本使用根盘中预装的 `mawk` 逐行处理测速输出。

## 准备板端文件

使用 [Orange Pi 5 Plus 吞吐基准](../../../../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md)
同一次构建的 Ubuntu 内核和 initramfs。内核须内建 `VIRTIO_MMIO`、
`VIRTIO_BLK` 和 `EXT4_FS`。模块与内核须来自同一内核构建。

在已配置 Zephyr SDK、`ZEPHYR_BASE` 和交叉工具链的开发机上构建回显固件，
再从配套基准的 initramfs 提取 Ubuntu 测试文件。构建脚本在临时目录中
给通用 Zephyr 基准添加开测前等待逻辑和逐档回显计数，仍使用原有通信协议和测试负载。

```sh
case_dir=apps/axvisor/normal/board-ballpick-robot/ivshmem
"$case_dir/build-zephyr.sh" /tmp/ballpick-ivshmem-zephyr
"$case_dir/prepare-assets.sh" /path/to/guest/ivshmem/benchmark \
  /tmp/ballpick-ivshmem-zephyr /tmp/ballpick-ivshmem-assets
(cd /tmp/ballpick-ivshmem-assets && sha256sum -c SHA256SUMS)
```

在板卡原生 Linux 中，把 `emmc/` 内的三个文件部署到
`/guest/ivshmem/robot-benchmark/`：

```text
/guest/ivshmem/robot-benchmark/
├── linux/Image
└── zephyr/
    ├── zephyr.bin
    └── zephyr.dtb
```

确认没有客户机使用 `jammy-0.img` 后备份镜像，再用 loop 设备将
镜像挂载到临时目录。把 `ubuntu/guest-tests/ivshmem/` 内的三个文件
预置到镜像内部的 `/guest-tests/ivshmem/`，核对哈希后卸载镜像。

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
