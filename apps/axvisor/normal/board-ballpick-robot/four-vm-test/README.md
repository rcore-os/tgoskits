# AxVisor 四客户机功能与并发性能测试

在同一次 Orange Pi 5 Plus 启动中运行 openEuler Embedded、Ubuntu Linux、Zephyr 和 ArceOS。
先检查四个客户机的功能，再保持四者在线，采集 openEuler Embedded 唤醒时延、Linux 文件读写和
Zephyr 定时器中断时延。ArceOS 的网络检查由 Linux 客户机通过 VirtIO 发起。

## 测试输入或条件

板卡根文件系统中有以下文件。

- openEuler Embedded（VM1）使用 `/guest/openeuler/openEuler-24.03-LTS-SP3` 和
  `/guest/rootfs-aarch64-openeuler-1.img`，分配 1 个 vCPU（CPU4）和 1 GiB 内存。
- Ubuntu Linux（VM2）使用 `/guest/linux/orangepi-5-plus` 和
  `/guest/rootfs-aarch64-orangepi-jammy-0.img`，分配 1 个 vCPU（CPU1）和 2 GiB 内存。
- Zephyr（VM3）使用 `/guest/zephyr/orangepi-5-plus` 和
  `/guest/zephyr/orangepi-5-plus.dtb`，分配 1 个 vCPU（CPU2）和 128 MiB 内存。
- ArceOS（VM4）使用预置的 `/guest/arceos/arceos-virtio-net-peer.bin`，
  分配 1 个 vCPU（CPU3）和 64 MiB 内存，固定地址为 `10.0.0.1/24`。
  制备板卡镜像时，使用本目录的 `configs/arceos-guest-build.toml` 生成该网络镜像。

本用例使用本目录下的 `configs/build.toml` 和 `configs/uboot-shell.toml`。
四个客户机的配置分别为 `configs/openeuler-embedded.toml`、`configs/linux.toml`、
`configs/zephyr.toml` 和 `configs/arceos.toml`。

openEuler Embedded 根盘需要预置 `/guest-tests/cyclictest-1.00/cyclictest`，
Ubuntu 根盘需要预置 `/guest-tests/iozone/iozone`。两个根盘由本会话独占。
Ubuntu 写入 IOZone 工作文件的 ext4 目录至少预留 320 MiB。
ArceOS 可达性测试会临时给 Ubuntu 测试网卡添加 `10.0.0.6/24`，确认该地址
与 ArceOS 的 `10.0.0.1/24` 可用于测试网络。

## 启动四个客户机

在构建机 TGOSKits 仓库根目录执行以下命令，使用已配置的默认板卡连接参数。
如需保存串口日志，可先执行 `script -q -f four-vm-serial.log`，
退出板卡会话后再退出记录 Shell。

```bash
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/four-vm-test/configs/build.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/four-vm-test/configs/uboot-shell.toml
```

出现 `axvisor:/$` 后逐条启动客户机，确认四台均为 `running`。

```text
vm pool
vm start 1
vm start 2
vm start 3
vm start 4
vm list
```

用 `vm console <ID>` 接入客户机，按 **Ctrl+X** 再按 **h** 返回 AxVisor。
切换控制台时客户机继续运行。重新接入已空闲的 Shell 后可按 Enter 刷新提示符。
功能和性能测试在同一次启动中依次执行，测试期间四台客户机均保持运行。

## 功能测试

### 1. openEuler Embedded

四台客户机均为 `running` 后，执行 `vm console 1`，在 openEuler Embedded 中运行：

```sh
cat /etc/os-release
uname -a
cat /proc/cpuinfo
cat /proc/meminfo
```

确认输出 openEuler Embedded 发行版、内核版本和 `aarch64` 架构。CPU 列表仅有 vCPU 0，
内存信息包含 `MemTotal` 和 `MemFree`。记录结果后返回 AxVisor。

### 2. Ubuntu Linux

在同一会话执行 `vm console 2`，在 Ubuntu 中运行：

```sh
cat /etc/os-release
uname -a
cat /proc/cpuinfo
cat /proc/meminfo
```

确认输出 Ubuntu 发行版、Linux 内核版本和 `aarch64` 架构。CPU 列表仅有 vCPU 0，
内存信息包含 `MemTotal` 和 `MemFree`。记录结果后返回 AxVisor。

### 3. Zephyr

在同一会话执行 `vm console 3`，在 Zephyr 中运行：

```text
kernel version
kernel thread list
device list
```

记录版本号，确认线程列表包含 `shell_uart` 和 `idle`，中断控制器和串口设备显示 `READY`。
检查结束后返回 AxVisor。

### 4. ArceOS

在 AxVisor 执行 `vm console 4`，确认启动日志中的 `VM4_VIRTIO_NET_READY` 显示
地址为 `10.0.0.1/24`。按 **Ctrl+X** 再按 **h** 返回 AxVisor，执行 `vm console 2`
进入 Ubuntu，向 ArceOS 发送 5 个 ping 请求。

```sh
ip addr add 10.0.0.6/24 dev eth0
ping -c 5 10.0.0.1
```

确认 5 发 5 收、丢包率 0%。记录结果后删除临时地址，再返回 AxVisor。

```sh
ip addr del 10.0.0.6/24 dev eth0
```

## 并发性能测试

功能测试完成后，在 AxVisor 执行 `vm list`，确认四台客户机仍为 `running`。
先启动 Ubuntu 的 IOZone，再启动 openEuler Embedded 的 cyclictest，最后在两个负载运行时
开始 Zephyr 中断时延测量。再次运行前，先保存已有的 `test.xls` 和 `/tmp/latency-ssh.log`。

### 1. Ubuntu Linux 启动 IOZone

在 AxVisor 执行 `vm console 2`。在 Ubuntu 中执行以下命令开始 256 MiB 的顺序和随机读写测试。
看到 IOZone 开始输出后，按 **Ctrl+X** 再按 **h** 返回 AxVisor。

```sh
cd /guest-tests/iozone
./iozone -a -s 256M -i 0 -i 1 -i 2 -Rb test.xls
```

### 2. openEuler Embedded 启动 cyclictest

在 AxVisor 执行 `vm console 1`。在 openEuler Embedded 中执行以下命令。
看到采样计数 `C` 开始增长后，立即按 **Ctrl+X** 再按 **h** 返回 AxVisor。

```sh
cd /guest-tests/cyclictest-1.00
./cyclictest -p 90 -m -i 10 -n -h 100 -l 1000000 --histfile=/tmp/latency-ssh.log
```

### 3. Zephyr 测量定时器中断时延

在 AxVisor 执行 `vm console 3`。看到 `zephyr:~$` 后运行：

```text
irq latency 30000
```

测量最长等待 30 秒，采满 10,000 个样本后可提前结束。从串口记录
`IRQ_LATENCY_BEGIN source=arch_timer`、`IRQ_LATENCY`、`IRQ_INTERVAL_DEVIATION`
和 `IRQ_TIMER_STATS`。本轮结束应出现 `IRQ_LATENCY_PASSED` 和 `state=passed result=0`。

### 4. 核对重叠并收取结果

1. Zephyr 回到 Shell 后，按 **Ctrl+X** 再按 **h** 返回 AxVisor，执行 `vm console 1`。
   查看 cyclictest 的采样计数 `C` 是否还在增长。
2. 按 **Ctrl+X** 再按 **h** 返回 AxVisor，执行 `vm console 2`，查看 IOZone 是否仍在执行读写。
   若两个负载在 Zephyr 采样前已启动、采样后仍在运行，则记录整轮并发有效。若切回时某项负载已结束，记录能确认的实际重叠范围。
3. 按 **Ctrl+X** 再按 **h** 返回 AxVisor，执行 `vm console 1`。等待 cyclictest 返回 Shell，
   用 `echo $?` 确认退出码为 `0`，再查看直方图。

   ```sh
   cat /tmp/latency-ssh.log
   ```

   核对 `Total` 与 `Histogram Overflows` 之和为 1,000,000。记录最小、平均、最大唤醒时延，
   单位为微秒，并在关机前保存 `/tmp/latency-ssh.log`。
4. 按 **Ctrl+X** 再按 **h** 返回 AxVisor，执行 `vm console 2`。等待 IOZone 输出
   `iozone test complete` 并返回 Shell。用 `echo $?` 确认退出码为 `0`，再查看报告。

   ```sh
   ls -lh /guest-tests/iozone/test.xls
   ```

   核对终端输出中的测试文件大小为 262144 KiB，顺序写、重写、顺序读、重读、随机读、随机写均有数据，
   并保存非空的 `test.xls`。

## 结束

按 **Ctrl+X** 再按 **h** 返回 AxVisor，执行 `vm list`，记录四台客户机的运行状态。
结果保存后，在 VM1 和 VM2 分别执行 `poweroff`。回到 AxVisor 停止 VM3 和 VM4，
确认四台均为 `stopped`，再删除本轮的四台 VM。

```text
vm stop 3
vm stop 4
vm list
vm delete 1
vm delete 2
vm delete 3
vm delete 4
vm list
```

看到 `No virtual machines found.` 后，按 **Ctrl+A** 再按 **x** 退出串口并释放板卡。
