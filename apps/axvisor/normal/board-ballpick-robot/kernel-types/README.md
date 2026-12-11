# ArceOS、StarryOS、Linux、Zephyr 与 openEuler Embedded 客户机检查

## 测试用途

通过 AxVisor 分别启动 ArceOS、StarryOS、Linux（Ubuntu 用户空间）、Zephyr 和 openEuler Embedded，检查启动、Shell、CPU、网络、文件读写及客户机工具运行。每个子测例独立启动一个客户机，可单独执行。

| 测试项 | 客户机 | 检查内容 |
| --- | --- | --- |
| [openEuler Embedded 功能测试](#openeuler-embedded-功能测试) | openEuler Embedded 客户机 | CPU 信息、VirtIO 网络 ping、根文件系统写入及读回 |
| [openEuler Embedded 定时唤醒时延测试](#openeuler-embedded-定时唤醒时延测试) | openEuler Embedded 客户机 | 使用 cyclictest 记录 100 万次定时唤醒的时延 |
| [Linux（Ubuntu）功能测试](linux/functional/README.md#22-ubuntu-基础功能测试) | Ubuntu 客户机 | CPU 信息、VirtIO 网络 ping、文件写入及读回、APT 安装并运行 hello |
| [Linux LMBench 测试](#linux-lmbench-测试) | Ubuntu 客户机 | 运算、内存、进程上下文切换、Pipe、小文件操作和回环 TCP |
| [Linux IOZone 文件系统读写测试](#linux-iozone-文件系统读写测试) | Ubuntu 客户机 | ext4 文件的顺序及随机读写吞吐 |
| [Zephyr 功能测试](#zephyr-功能测试) | Zephyr 客户机 | 版本查询、线程列表和设备就绪状态 |
| [StarryOS 功能测试](#starryos-功能测试) | StarryOS 客户机 | 系统及 CPU 信息、文件写入及读回、公网域名 ping |
| [ArceOS 功能测试](arceos/README.md) | ArceOS 客户机 | 启动、Shell 命令列表、版本查询和退出 |

板卡启动与客户机信息查询见 [瑞芯微 RK3588 芯片适配测试](linux/functional/README.md#21-瑞芯微-rk3588-芯片适配测试)，可复用 Ubuntu 功能测试的启动配置。

## 边界

每次只启动所选子测例的一个客户机，手工输入该客户机的检查命令。各子测例独立判定。cyclictest、LMBench 和 IOZone 记录数值，不以某次历史性能作为固定门槛。

## 运行前确认

ArceOS 功能用例使用板端预置的 `/guest/arceos/arceos-vm-shell.bin`。StarryOS、Ubuntu 和 Zephyr 的镜像和测试工具由 tgosimages 构建并部署到板卡。openEuler Embedded 的镜像按下文单独准备。

### 构建和部署镜像

在 tgosimages 仓库构建：

```bash
./build.sh platform orangepi-5-plus all
```

将同一轮构建的内核、Zephyr 配套 DTB 和两份独立 ext4 部署到板卡原生 Linux：

```text
/guest/
├── linux/orangepi-5-plus
├── starry/orangepi-5-plus
├── zephyr/
│   ├── orangepi-5-plus
│   └── orangepi-5-plus.dtb
├── rootfs-aarch64-orangepi-jammy-0.img  # Ubuntu
└── rootfs-aarch64-orangepi-jammy-1.img  # StarryOS
```

Ubuntu 虚拟根盘内预置 LMBench：

```text
/guest-tests/
└── lmbench/bin/Linux/
```

StarryOS 使用支持 virtio-blk、virtio-net 的 Error 日志镜像。Ubuntu 功能和 LMBench 使用已有的 `rootfs-aarch64-orangepi-jammy-0.img`，由镜像的 `/sbin/init` 启动并自动登录串口。

### openEuler Embedded 镜像

从 [openEuler Embedded 24.03 LTS SP3 发布目录](https://repo.openeuler.org/openEuler-24.03-LTS-SP3/embedded_img/aarch64/qemu-aarch64-kernel6/) 下载 ARM64 的 `Image` 和同批 `rootfs.cpio.gz`，核对官方 SHA-256。按归档中的权限和属主解包，用 `mke2fs -t ext4 -d <解包目录>` 生成无分区表的 ext4 镜像，再部署到板卡原生 Linux 的 eMMC。

```text
/guest/openeuler/openEuler-24.03-LTS-SP3  # 官方 Image，6.6.0-openeuler
/guest/rootfs-aarch64-openeuler-1.img    # 功能和 cyclictest 共用的 ext4 根盘
```

功能和 cyclictest 用例分别启动客户机，依次使用板上的 `rootfs-aarch64-openeuler-1.img`。镜像的 `/sbin/init` 挂载文件系统并启动串口，`eth0` 使用 DHCP。

在这份根盘中预装 `/guest-tests/cyclictest-1.00/cyclictest`。用 rt-tests 1.0 源码构建支持 CPU 范围解析的 AArch64 程序，例如用 `NUMA=1` 静态链接 libnuma。

### 客户机资源与前提

StarryOS 手工和自动用例均需通过 VirtIO 网卡解析 `www.baidu.com` 并收到该目标的 Ping 回复。

Ubuntu 客户机需要 `ip`、`dhclient`、`ping`、`curl`、`apt`、`apt-get` 和 `timeout`。功能测试需要 DHCP、DNS、到 `www.baidu.com` 的公网连通性以及可达的 Jammy ARM64 软件源。

Ubuntu 功能和 LMBench 使用 1 vCPU 和 2 GiB 内存，StarryOS 使用 1 vCPU 和 1 GiB 内存。两者均固定到 MPIDR `0x400`，分别独立启动。Zephyr 使用 1 vCPU 和 128 MiB 内存，MPIDR 为 `0x100`。

openEuler Embedded 使用 4 vCPU 和 1 GiB 内存，绑定 MPIDR `0x400`、`0x500`、`0x600`、`0x700`。客户机通过虚拟 PL011 进入 shell，从 VirtIO 块设备 `/dev/vda` 挂载 ext4 根文件系统。功能用例通过 VirtIO 网卡和板卡的 RTL8125 上联联网，需要 DHCP、DNS 和到 `www.baidu.com` 的公网连通性。

单客户机 IOZone 使用直通的 eMMC 控制器。在开发阶段，从板卡原生 Ubuntu 登录测试账号，将 AArch64 版 IOZone 3.511 放到 `$HOME/guest-tests/iozone/iozone` 并设为可执行，可复用 Ubuntu 虚拟根盘内的同版程序。板卡需配置该账号的串口自动登录。客户机的 `/var/tmp` 位于该分区，需至少预留 1088 MiB。手工和自动用例都使用 1 GiB 文件。

## 启动

先用仓库中的交互配置启动选定客户机，再进入客户机准备运行环境。交互入口不注入测试命令，各功能项由测试者按输出判定。

### 选择配置并启动

将命令中的 `<板卡类型>`、`<服务地址>`、`<端口>` 替换为实际值。

在构建机的 TGOSKits 仓库根目录准备工具链并查询板卡服务：

```bash
export PATH=/opt/aarch64-linux-musl-cross/bin:$PATH
cargo xtask board ls --server <服务地址> --port <端口>
```

Ubuntu 功能测试的启动命令见 [Ubuntu 客户机手工测试](linux/functional/README.md#12-进入-ubuntu-客户机)。其余命令按上表顺序列出。切换测试前先结束当前板卡会话。

```bash
# openEuler Embedded 功能和定时唤醒时延测试
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/openeuler-embedded/functional/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/openeuler-embedded/configs/openeuler-embedded-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Linux LMBench 测试
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/lmbench/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/configs/linux-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Linux IOZone 文件系统读写测试
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/iozone/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/iozone/configs/uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Zephyr 功能测试
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/zephyr/functional/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/zephyr/configs/zephyr-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# StarryOS 功能测试
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/starry/functional/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/starry/configs/starry-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# ArceOS 功能测试
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/arceos/configs/build.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/arceos/configs/uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

### 进入客户机并准备环境

看到 `axvisor:/$` 后先执行 `vm list`，再进入相应控制台：

| 客户机   | AxVisor 命令     | 客户机提示符       |
| -------- | ---------------- | ------------------ |
| ArceOS | `vm console 1` | `arceos:/$` |
| Ubuntu 功能、LMBench | `vm console 1` | `root@<主机名>:~#` |
| Ubuntu IOZone | `vm console 1` | `orangepi@<主机名>:~$` |
| StarryOS | `vm console 1` | `root@starry:~#` |
| Zephyr   | `vm console 1` | `zephyr:~$`      |

openEuler Embedded 使用 `vm console 1`。Ubuntu 和两个 openEuler Embedded 用例均使用根盘自己的 init。后续检查在各自客户机内执行。

交互配置不设置终端总超时，空的 `shell_check_steps` 和 `fail_regex` 将输入与结果判定交给测试者。`Ctrl+X` 后按 `h` 返回 AxVisor；`Ctrl+A` 后按 `x` 释放板卡。外层命令返回 0 仅表示会话正常结束，不替代后续功能判定。

## openEuler Embedded 功能测试

用 `openeuler-embedded/functional` 启动。看到 `axvisor:/$` 后，先用 `vm list` 确认 openEuler Embedded 客户机处于 `running`，再进入客户机串口。

```text
vm list
vm console 1
```

等客户机完成系统初始化并出现 shell 提示符后，逐项执行下面的命令。

### 查看 CPU 信息

客户机开机时已挂载 `/proc`。查看 CPU 信息。

```sh
cat /proc/cpuinfo
```

查看输出中的 `processor`，应列出 0、1、2、3。

### 测试网络

虚拟网卡 `eth0` 开机时通过 DHCP 配置。直接 ping 百度，看到回复后按 Ctrl+C 结束。

```sh
ping www.baidu.com
```

### 测试文件读写

选一个未使用的测试文件名，用 `echo` 写入，再用 `cat` 读回。下例应输出 `Hello, openEuler Embedded!`。

```sh
echo 'Hello, openEuler Embedded!' > /root/openeuler-test.txt
cat /root/openeuler-test.txt
```

测试结束后删除测试文件，写回磁盘并关闭客户机。

```sh
rm /root/openeuler-test.txt
sync
poweroff
```

## openEuler Embedded 定时唤醒时延测试

使用[共用的 openEuler Embedded 启动命令](#选择配置并启动)。看到 `axvisor:/$` 后，先用 `vm list` 确认 openEuler Embedded 客户机处于 `running`，再进入客户机串口。

```text
vm list
vm console 1
```

进入客户机 Shell 后运行 cyclictest。系统启动时已挂载 `/proc` 和 `/sys`，测试程序测量计划唤醒时间与测量线程实际运行时间的差值。

```sh
cd /guest-tests/cyclictest-1.00
./cyclictest -p 90 -m -i 10 -n -h 100 -l 1000000 -a 2-3 \
  --histfile=/tmp/latency-ssh.log
echo "CYCLICTEST_EXIT=$?"
cat /tmp/latency-ssh.log
```

期望程序退出 0，默认测量线程绑定客户机 CPU 2，直方图桶内样本与溢出合计 100 万。自动执行还会保留亲和性证据，并将直方图保存到客户机 ext4 的 `/root/openeuler-embedded-cyclictest.*/latency-ssh.log`。

## Linux LMBench 测试

需要输出系统调用、上下文切换和带宽等完整对照项时，使用 [LMBench 汇总对照测试](linux/lmbench/README.md)。

用 `linux/lmbench` 启动，运行下列六类代表性负载并记录各自的测量结果。在 AxVisor Shell 执行 `vm list` 确认 Ubuntu 客户机正在运行，再执行 `vm console 1`。Ubuntu 的 systemd 在启动时挂载 `/proc` 和 `/sys` 并启用回环接口。进入客户机后切换到预置工具目录。

```sh
cd /guest-tests/lmbench/bin/Linux
```

### 运算时延

运行 `lat_ops`，等待程序自行结束并返回 Shell。输出应包含 `integer add` 等运算时延。

```bash
./lat_ops -N 1
echo $?
```

### 内存带宽

运行 `bw_mem`，查看 8 MiB 数据块的读取带宽。

```bash
./bw_mem -N 1 8m rd
echo $?
```

### 上下文切换

运行 `lat_ctx`，查看两个进程的上下文切换时延。

```bash
./lat_ctx -N 1 -s 0 2
echo $?
```

### Pipe 时延

运行 `lat_pipe`，查看 `Pipe latency`。

```bash
./lat_pipe -N 1
echo $?
```

### 文件系统

创建一个新的测试目录，运行 `lat_fs` 并查看 4 KiB 小文件的创建和删除速率。若下例目录已存在，换一个新目录。

```bash
mkdir /var/tmp/lmbench-fs
./lat_fs -N 1 -s 4k /var/tmp/lmbench-fs
echo $?
rmdir /var/tmp/lmbench-fs
```

结果应有一行以 `4k` 开头，包含创建和删除速率。

### TCP 时延

先启动客户机内的 TCP 服务端，再通过客户机回环地址测量 TCP 时延。流量在客户机网络栈内往返。

```bash
./lat_tcp -s
./lat_tcp -N 1 127.0.0.1
echo $?
./lat_tcp -S 127.0.0.1
```

最后一条命令用于关闭本段启动的服务端，测量失败时也应执行。

## Linux IOZone 文件系统读写测试

用 `linux/iozone` 启动。看到 `axvisor:/$` 后执行 `vm list`。确认 Ubuntu 正在运行，再进入客户机 Shell。

```text
vm list
vm console 1
```

在 Ubuntu 客户机中执行以下命令。第一条应显示 `/dev/mmcblk0p2 ext4`，第二条的 `Available` 应至少为 1088 MiB。

```sh
findmnt -n -o SOURCE,FSTYPE -T /var/tmp
df -Pm /var/tmp
```

在该分区上的临时目录运行测试，记录顺序写、重写、顺序读、重读、随机读和随机写的吞吐。

```sh
cd "$(mktemp -d /var/tmp/linux-iozone.XXXXXX)"
"$HOME/guest-tests/iozone/iozone" -a -s 1g -i 0 -i 1 -i 2 -Rb test.xls
echo $?
ls -lh test.xls
```

确认退出码为 `0`，串口出现 `iozone test complete`，且 `test.xls` 非空。保存报告后，可删除本次临时目录。自动入口使用同样的文件大小和测量项目，并转发实时输出。日志和报告保存在 `CASE_PASSED` 指出的 `/var/tmp/linux-iozone.*/` 目录。

## Zephyr 功能测试

用 `zephyr/functional` 启动，在 AxVisor Shell 执行 `vm list` 和 `vm console 1`。在 `zephyr:~$` 下依次执行：

```text
kernel version
kernel thread list
device list
```

要求输出实际 Zephyr 版本号、包含 shell_uart 和 idle 的线程列表、至少一个 READY 设备。三个命令全部成功才通过。

## StarryOS 功能测试

在构建机仓库根目录，执行[上面的 StarryOS 功能启动命令](#选择配置并启动)。看到 `axvisor:/$` 后，确认 StarryOS 客户机处于 `running`，再进入客户机。

```text
vm list
vm console 1
```

看到 `root@starry:~#` 后，查看系统和 CPU 信息。预期 `uname -a` 显示系统信息，`/proc/cpuinfo` 显示一个处理器，编号为 0。

```sh
uname -a
cat /proc/cpuinfo
```

确认测试文件名未被占用后，写入文件并读回。预期输出 `Hello, StarryOS!`。

```sh
echo 'Hello, StarryOS!' > /root/starry-test.txt
cat /root/starry-test.txt
rm /root/starry-test.txt
```

在 StarryOS 客户机中执行以下命令，验证公网域名解析和 Ping 连通性。收到回复后按 `Ctrl+C` 结束，记录收发统计。

```sh
ping www.baidu.com
```

## ArceOS 功能测试

启动预置的 ArceOS Shell 镜像，使用 `help`、`uname` 和 `exit` 检查命令列表、版本查询和退出。完整操作见 [ArceOS 功能测试](arceos/README.md)。

## 判定

各子测例按对应命令的输出和退出码独立判定。cyclictest 核对 100 万次唤醒样本，LMBench 核对六类测量结果，IOZone 核对读写测试完成且结果文件非空。时延和吞吐按实际测量记录。手工测试以客户机中的检查结果为准。

## 结束

Ubuntu 功能、LMBench 及两个 openEuler Embedded 用例在读取结果后，在客户机中执行 `poweroff`，等待返回 AxVisor。IOZone 客户机使用 `systemctl poweroff` 关闭物理根盘上的 Ubuntu。其他使用可写根盘的客户机在结束前执行 `sync`。如果仍在客户机控制台，按 Ctrl+X、h 返回 AxVisor，然后按 Ctrl+A、x 退出会话。记录实际源码版本、镜像哈希、运行命令和本轮日志，作为结果依据。

## 自动执行与结果（可选）

七项测试提供自动入口，运行器执行客户机命令并判定结果。Ubuntu 功能测试的自动入口见 [Ubuntu 用例说明](linux/functional/README.md#4-自动运行-ubuntu-功能测试)。ArceOS 的 Shell 检查按其手工步骤执行。

### 执行子测例

在构建机 TGOSKits 仓库根目录执行需要的子测例，每个外层 Cargo 命令都必须返回0：

```bash
# openEuler Embedded 功能测试
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/openeuler-embedded/functional \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# openEuler Embedded 定时唤醒时延测试
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/openeuler-embedded/cyclictest \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Linux LMBench 测试
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/linux/lmbench \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Linux IOZone 文件系统读写测试
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/linux/iozone \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Zephyr 功能测试
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/zephyr/functional \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# StarryOS 功能测试
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/starry/functional \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

自动测例的 ping 目标及 APT 校时服务地址写在对应板卡配置中，更换目标时修改对应子测例的配置，手动执行则修改命令中的地址；构建机的 `--server` 和 `--port` 只用于连接板卡服务，不会覆盖这些客户机命令。

### 通过判定

Ubuntu、StarryOS 和 openEuler Embedded 的自动用例以各自的 `CASE_PASSED` 行和外层命令退出码 0 为准，例如：

```text
CASE_PASSED case=starry-functional results=...
```

其中名称随子测例变化。`CASE_FAILED`、超时、工具错误或结果缺失均为失败。Zephyr 由版本、线程和 READY 设备检查判定。

Ubuntu 功能、LMBench 和 StarryOS 的自动结果位于客户机的 `/var/tmp/kernel-types/`，IOZone 的目录为 `/var/tmp/linux-iozone.*/`，openEuler Embedded cyclictest 的结果位于客户机的 `/root/openeuler-embedded-cyclictest.*/`。具体路径随日志打印。手动步骤按各退出码及输出判定，不会自动产生 CASE_PASSED。


## 配置说明

Ubuntu 功能和 LMBench 共用 [linux/configs/linux.toml](linux/configs/linux.toml)，由 Ubuntu 的 `/sbin/init` 启动。单客户机 IOZone 使用独立的[直通客户机配置](linux/iozone/configs/linux.toml)和[交互配置](linux/iozone/configs/uboot-shell.toml)。openEuler Embedded 功能和 cyclictest 共用 [openEuler Embedded 客户机配置](openeuler-embedded/configs/openeuler-embedded.toml)。[StarryOS 客户机配置](starry/configs/starry.toml) 和 [Zephyr 客户机配置](zephyr/configs/zephyr.toml) 分别定义对应系统的镜像和设备。各系统 `configs/` 下的 `*-uboot-shell.toml` 提供交互启动参数。各子测例的构建和自动检查配置保存在各自目录中，可由测试人员按需执行。

- `build-aarch64-unknown-none-softfloat.toml`：构建 AxVisor，注册该客户机。
- `board-ballpick-robot.toml`：启动参数、客户机命令及结果判定。

这里的 Cargo 命令负责构建 AxVisor 并运行选定客户机。运行前按对应的资产准备步骤部署内核、根盘和测试工具。
