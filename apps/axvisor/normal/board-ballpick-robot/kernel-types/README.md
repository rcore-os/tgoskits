# ArceOS、StarryOS、Linux、Zephyr 与 openEuler Embedded 客户机检查

## 测试用途

通过 AxVisor 分别启动 ArceOS、StarryOS、Linux（Ubuntu 用户空间）、Zephyr 和 openEuler Embedded，检查启动、Shell、CPU、网络、文件读写及客户机工具运行。每个子测例独立启动一个客户机，可单独执行。

| 子测例                | 客户机        | 检查内容                             |
| --------------------- | ------------- | ------------------------------------ |
| [`arceos`](arceos/README.md) | ArceOS，VM1 | Shell 命令列表、版本和退出 |
| `starry/functional` | StarryOS，VM1 | 系统信息、文件读写、网络 ping |
| [瑞芯微 RK3588 芯片适配](#瑞芯微-rk3588-芯片适配测试) | Ubuntu 客户机 | Linux 启动、内核、设备树兼容标识和 CPU 信息 |
| `linux/functional`  | Ubuntu，VM1   | CPU、网络、文件读写、APT 安装并运行 hello |
| `linux/lmbench`     | Ubuntu，VM1   | 六类固定 LMBench 子项                |
| `linux/iozone`      | Ubuntu，VM1   | 顺序及随机读写，手工 1 GiB、自动 512 MiB |
| `zephyr/functional` | Zephyr，VM1   | 版本、线程、设备列表                 |
| `openeuler-embedded/functional` | openEuler Embedded，VM1 | 4 vCPU 信息、公网域名 ping、VirtIO 根盘读写 |
| `openeuler-embedded/cyclictest` | openEuler Embedded，VM1 | cyclictest 1.00、CPU 2 亲和与 100 万次唤醒 |

cyclictest、LMBench 和 IOZone 记录实际结果，不设置性能数值门槛。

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

Ubuntu 根盘内预置 LMBench 和 IOZone：

```text
/guest-tests/
├── lmbench/bin/Linux/
└── iozone/iozone
```

StarryOS 使用支持 virtio-blk、virtio-net 的 Error 日志镜像。Ubuntu 功能、LMBench 和 IOZone 使用已有的 `rootfs-aarch64-orangepi-jammy-0.img`，由镜像的 `/sbin/init` 启动并自动登录串口。

### openEuler Embedded 镜像

从 [openEuler Embedded 24.03 LTS SP3 发布目录](https://repo.openeuler.org/openEuler-24.03-LTS-SP3/embedded_img/aarch64/qemu-aarch64-kernel6/) 下载 ARM64 的 `Image` 和同批 `rootfs.cpio.gz`，核对官方 SHA-256。按归档中的权限和属主解包，用 `mke2fs -t ext4 -d <解包目录>` 生成无分区表的 ext4 镜像，再部署到板卡原生 Linux 的 eMMC。

```text
/guest/openeuler/openEuler-24.03-LTS-SP3  # 官方 Image，6.6.0-openeuler
/guest/rootfs-aarch64-openeuler-1.img    # 功能和 cyclictest 共用的 ext4 根盘
```

功能和 cyclictest 用例分别启动客户机，依次使用板上的 `rootfs-aarch64-openeuler-1.img`。镜像的 `/sbin/init` 挂载文件系统并启动串口，`eth0` 使用 DHCP。

在这份根盘中预装 `/guest-tests/cyclictest-1.00/cyclictest`。用 rt-tests 1.0 源码构建支持 CPU 范围解析的 AArch64 程序，例如用 `NUMA=1` 静态链接 libnuma。

### 客户机资源与前提

Ubuntu 客户机需要 `ip`、`dhclient`、`ping`、`curl`、`apt`、`apt-get` 和 `timeout`。功能测试需要 DHCP、DNS、到 `www.baidu.com` 的公网连通性以及可达的 Jammy ARM64 软件源。

Linux 使用 1 vCPU 和 2 GiB 内存，StarryOS 使用 1 vCPU 和 1 GiB 内存。两者均固定到 MPIDR `0x400`，分别独立启动。Zephyr 使用 1 vCPU 和 128 MiB 内存，MPIDR 为 `0x100`。

openEuler Embedded 使用 4 vCPU 和 1 GiB 内存，绑定 MPIDR `0x400`、`0x500`、`0x600`、`0x700`。客户机通过虚拟 PL011 进入 shell，从 VirtIO 块设备 `/dev/vda` 挂载 ext4 根文件系统。功能用例通过 VirtIO 网卡和板卡的 RTL8125 上联联网，需要 DHCP、DNS 和到 `www.baidu.com` 的公网连通性。

IOZone 需要可写的 ext4。手工测试使用 1 GiB 文件，工具目录至少预留 1088 MiB。自动用例使用 512 MiB 文件，`/var/tmp` 至少预留 576 MiB。

## 启动

先用仓库中的交互配置启动选定客户机，再进入客户机准备运行环境。交互入口不注入测试命令，各功能项由测试者按输出判定。

### 选择配置并启动

将命令中的 `<板卡类型>`、`<服务地址>`、`<端口>` 替换为实际值。

在构建机的 TGOSKits 仓库根目录准备工具链并查询板卡服务：

```bash
export PATH=/opt/aarch64-linux-musl-cross/bin:$PATH
cargo xtask board ls --server <服务地址> --port <端口>
```

根据需要选择下面的一条启动命令，每次只执行一个子测例。各命令直接指定宿主构建配置和对应操作系统的交互配置：

```bash
# ArceOS 功能
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/arceos/configs/build.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/arceos/configs/uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# StarryOS 功能
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/starry/functional/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/configs/starry-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Linux 功能
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/functional/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/configs/linux-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Linux LMBench
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/lmbench/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/configs/linux-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Linux IOZone
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/iozone/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/configs/linux-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>

# Zephyr 功能
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/zephyr/functional/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/configs/zephyr-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

openEuler Embedded 手工启动时，将 `case_dir` 设为 `functional` 或 `cyclictest`。

```bash
base=apps/axvisor/normal/board-ballpick-robot/kernel-types
case_dir=functional
cargo xtask axvisor board \
  --config "$base/openeuler-embedded/$case_dir/build-aarch64-unknown-none-softfloat.toml" \
  --board-config "$base/openeuler-embedded/configs/openeuler-embedded-uboot-shell.toml" \
  --board-type BallPick-Robot --server <服务地址> --port <端口>
```

每换一个子测例，先结束前一次会话，再执行相应命令；同一操作系统的子测例共用一份交互配置。

### 进入客户机并准备环境

看到 `axvisor:/$` 后先执行 `vm list`，再进入相应控制台：

| 客户机   | AxVisor 命令     | 客户机提示符       |
| -------- | ---------------- | ------------------ |
| ArceOS | `vm console 1` | `arceos:/$` |
| Ubuntu 功能、LMBench、IOZone | `vm console 1` | `root@<主机名>:~#` |
| StarryOS | `vm console 1` | `root@starry:~#` |
| Zephyr   | `vm console 1` | `zephyr:~$`      |

openEuler Embedded 使用 `vm console 1`。Ubuntu 和两个 openEuler Embedded 用例均使用根盘自己的 init。后续检查在各自客户机内执行。

交互配置不设置终端总超时，空的 `shell_check_steps` 和 `fail_regex` 将输入与结果判定交给测试者。`Ctrl+X` 后按 `h` 返回 AxVisor；`Ctrl+A` 后按 `x` 释放板卡。外层命令返回 0 仅表示会话正常结束，不替代后续功能判定。

## 场景 1：StarryOS 功能

在构建机仓库根目录，执行[上面的 StarryOS 功能启动命令](#选择配置并启动)。看到 `axvisor:/$` 后，确认 VM1（`starry`）处于 `running`，再进入客户机。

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

测试网络。收到回复后按 `Ctrl+C`，查看收发统计，确认返回 Shell。

```sh
ping www.baidu.com
```

## 瑞芯微 RK3588 芯片适配测试

在捡球机器人平台上启动 AxVisor 和 Ubuntu 客户机，检查客户机能否读取 Linux 内核、设备树兼容标识和 CPU 信息。本手工测试复用 `linux/functional` 的构建配置及 Ubuntu 交互启动配置。

1. 在开发主机进入 `tgoskits` 目录，执行以下命令编译并启动 AxVisor。交互配置会自动启动 Ubuntu 客户机。

   ```bash
   cargo xtask axvisor board \
     --config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/functional/build-aarch64-unknown-none-softfloat.toml \
     --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/configs/linux-uboot-shell.toml
   ```

2. 看到 `axvisor:/$` 后，执行 `vm list` 确认 Ubuntu 客户机为 `running`，再执行 `vm console 1` 进入客户机的 Linux Shell。

   ```text
   vm list
   vm console 1
   ```

3. 在 Ubuntu 中依次执行以下命令并记录输出。`uname -a` 查看内核版本和体系结构，`cat /proc/cpuinfo` 查看处理器编号和 CPU 标识，`cat /proc/device-tree/compatible` 查看客户机设备树的兼容标识，`lscpu` 汇总 CPU 架构和数量。

   ```sh
   uname -a
   cat /proc/cpuinfo
   cat /proc/device-tree/compatible
   lscpu
   ```

   确认四条命令均成功执行并输出相应的内核、设备树兼容标识和 CPU 信息。

4. 按 `Ctrl+X`，松开后按 `h`。看到 `axvisor:/$` 后执行 `vm list`，确认 Ubuntu 客户机仍为 `running`。

   ```text
   vm list
   ```

5. 在 `axvisor:/$` 按 `Ctrl+A`，松开后按 `x` 退出串口会话并释放板卡。

## 场景 3：Linux 功能

用 `linux/functional` 的配置启动 Ubuntu。看到 `axvisor:/$` 后，先用 `vm list` 确认 VM1（`ubuntu`）处于 `running`，再进入客户机串口。

```text
vm list
vm console 1
```

看到 `root@<主机名>:~#` 后，依次检查 CPU、网络、文件读写和 APT。systemd 已挂载 `/proc`、`/dev/pts`，串口由根盘的 `serial-getty@ttyS0` 配置自动登录 root。

### 查看 CPU 信息

```sh
cat /proc/cpuinfo
```

预期看到一个 `processor` 条目，编号为 0。

### 测试网络

先用 `ip -4 addr show dev eth0` 查看地址。若没有 IPv4 地址，执行：

```sh
ip link set eth0 up
dhclient -1 eth0
```

然后 ping 百度。收到回复后按 Ctrl+C 结束。

```sh
ping www.baidu.com
```

### 测试文件读写

选一个未使用的测试文件名，写入内容后读回。下例应输出 `Hello, Ubuntu!`。

```sh
echo 'Hello, Ubuntu!' > /root/ubuntu-test.txt
cat /root/ubuntu-test.txt
rm /root/ubuntu-test.txt
```

### 用 APT 安装软件包

先用 `date -u` 查看客户机时间。若时间不准，在构建机运行 `date -u '+%Y-%m-%d %H:%M:%S'`，把输出填入客户机的 `date -u -s '<当前 UTC 时间>'`。当前串口用户是 root，直接运行以下命令。等 `apt-get update` 成功后再安装。

```sh
apt-get update
apt-get install -y --reinstall hello
hello
```

索引更新和安装均应成功，`hello` 应输出 `Hello, world!`。如果 `hello` 是本次新装的，测试后执行 `apt-get purge -y hello`。自动用例从板卡服务获取当前时间，使用临时软件源和缓存，并按测试前的安装状态清理。

## 场景 4：Linux LMBench

用 `linux/lmbench` 启动。在 AxVisor Shell 执行 `vm list` 确认 VM1 正在运行，再执行 `vm console 1`。Ubuntu 的 systemd 在启动时挂载 `/proc` 和 `/sys` 并启用回环接口。进入客户机后切换到预置工具目录。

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

先在后台启动本机服务端，再通过客户机回环地址测量 TCP 时延。

```bash
./lat_tcp -s
./lat_tcp -N 1 127.0.0.1
echo $?
./lat_tcp -S 127.0.0.1
```

最后一条命令用于关闭本段启动的服务端，测量失败时也应执行。

## 场景 5：Linux IOZone

用 `linux/iozone` 启动。看到 `axvisor:/$` 后先用 `vm list` 确认 VM1 正在运行，再用 `vm console 1` 进入客户机。看到 `root@<主机名>:~#` 后可以继续，Ubuntu 启动时已挂载 `/proc`。

```text
vm list
vm console 1
```

### 检查磁盘空间

进入根盘预置的 IOZone 工具目录，查看当前目录所在文件系统的可用空间。

```sh
cd /guest-tests/iozone
df -Pm .
```

查看 `Available`，至少应有 1088 MiB。

### 运行测试

用 1 GiB 文件测试顺序写和重写、顺序读和重读、随机读写。等待命令结束，再查看退出码和报告。

```sh
./iozone -a -s 1g -i 0 -i 1 -i 2 -Rb test.xls
echo $?
ls -lh test.xls
```

退出码应为 `0`，串口应输出顺序及随机读写的结果和 `iozone test complete`。报告保存在当前目录的 `test.xls`，文件应非空。

## 场景 6：Zephyr 功能

用 `zephyr/functional` 启动，在 AxVisor Shell 执行 `vm list` 和 `vm console 1`。在 `zephyr:~$` 下依次执行：

```text
kernel version
kernel thread list
device list
```

要求输出实际 Zephyr 版本号、包含 shell_uart 和 idle 的线程列表、至少一个 READY 设备。三个命令全部成功才通过。

## 场景 7：openEuler Embedded 功能

用 `case_dir=functional` 启动。看到 `axvisor:/$` 后，先用 `vm list` 确认 VM1（`openeuler-embedded`）处于 `running`，再进入客户机串口。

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

## 场景 8：openEuler Embedded cyclictest

用 `case_dir=cyclictest` 启动。看到 `axvisor:/$` 后，先用 `vm list` 确认 VM1（`openeuler-embedded`）处于 `running`，再进入客户机串口。

```text
vm list
vm console 1
```

进入客户机 Shell 后运行 cyclictest。系统启动时已挂载 `/proc` 和 `/sys`。

```sh
cd /guest-tests/cyclictest-1.00
./cyclictest -p 90 -m -i 10 -n -h 100 -l 1000000 -a 2-3 \
  --histfile=/tmp/latency-ssh.log
echo "CYCLICTEST_EXIT=$?"
cat /tmp/latency-ssh.log
```

期望程序退出 0，默认测量线程绑定客户机 CPU 2，直方图桶内样本与溢出合计 100 万。自动执行还会保留亲和性证据，并将直方图保存到客户机 ext4 的 `/root/openeuler-embedded-cyclictest.*/latency-ssh.log`。

## 判定

各子测例按各自命令输出和退出码独立判定。Linux、StarryOS 和 openEuler Embedded 的读写与网络操作须实际成功；cyclictest 须核对100万样本；LMBench、IOZone 须完成指定工作量；Zephyr 须完成版本、线程和设备三项查询。手动流程不会自动打印 `CASE_PASSED`，不能只凭退出串口成功认定通过。

## 结束

场景 3、4、5 和 7 在客户机中执行 `poweroff`，等待返回 AxVisor。其他使用可写根盘的客户机在结束前执行 `sync`。如果仍在客户机控制台，按 Ctrl+X、h 返回 AxVisor，然后按 Ctrl+A、x 退出会话。记录实际源码版本、镜像哈希、运行命令和本轮日志，作为结果依据。

## 自动执行与结果（可选）

自动执行使用与手动步骤相同的子测例配置，由运行器代替人工输入并判定结果。

### 执行子测例

在构建机 TGOSKits 仓库根目录执行需要的子测例，每个外层 Cargo 命令都必须返回0：

```bash
# StarryOS：CPU、文件读写和局域网 ping
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/starry/functional \
  --board-type <板卡类型> --server <服务地址> --port <端口>
# Ubuntu：CPU、文件、网络、APT 安装并运行 hello
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/linux/functional \
  --board-type <板卡类型> --server <服务地址> --port <端口>
# Ubuntu：六类 LMBench 子项
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/linux/lmbench \
  --board-type <板卡类型> --server <服务地址> --port <端口>
# Ubuntu：512 MiB 文件的顺序及随机读写
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/linux/iozone \
  --board-type <板卡类型> --server <服务地址> --port <端口>
# Zephyr：版本、线程和设备列表
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/zephyr/functional \
  --board-type <板卡类型> --server <服务地址> --port <端口>
# openEuler Embedded 功能
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/openeuler-embedded/functional \
  --board-type BallPick-Robot --server <服务地址> --port <端口>
# openEuler Embedded cyclictest
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/openeuler-embedded/cyclictest \
  --board-type BallPick-Robot --server <服务地址> --port <端口>
```

自动测例的 ping 目标及 APT 校时服务地址写在对应板卡配置中，更换目标时修改对应子测例的配置，手动执行则修改命令中的地址；构建机的 `--server` 和 `--port` 只用于连接板卡服务，不会覆盖这些客户机命令。

### 通过判定

Linux、StarryOS 和 openEuler Embedded 自动用例必须输出与子测例名称对应的独占行：

```text
CASE_PASSED case=starry-functional results=...
```

其中名称随子测例变化。`CASE_FAILED`、超时、工具错误或结果缺失均为失败。Zephyr 由版本、线程和 READY 设备检查判定。

Ubuntu 和 StarryOS 的自动结果位于客户机的 `/var/tmp/kernel-types/`，openEuler Embedded cyclictest 的结果位于客户机的 `/root/openeuler-embedded-cyclictest.*/`。具体路径随日志打印。手动步骤按各退出码及输出判定，不会自动产生 CASE_PASSED。


## 配置说明

Ubuntu 功能、LMBench 和 IOZone 共用 [configs/linux.toml](configs/linux.toml)，由 Ubuntu 的 `/sbin/init` 启动。[configs/starry.toml](configs/starry.toml)、[configs/zephyr.toml](configs/zephyr.toml) 和 [openeuler-embedded/configs/openeuler-embedded.toml](openeuler-embedded/configs/openeuler-embedded.toml) 分别定义其他客户机的镜像、磁盘和设备。openEuler Embedded 两个用例共用一份配置。对应的 `configs/*-uboot-shell.toml` 提供交互启动参数。每个子测例目录另包含：

- `build-aarch64-unknown-none-softfloat.toml`：构建 AxVisor，注册该客户机。
- `board-ballpick-robot.toml`：启动参数、客户机命令及结果判定。

这里的 Cargo 命令负责构建 AxVisor 并运行选定客户机。运行前按对应的资产准备步骤部署内核、根盘和测试工具。
