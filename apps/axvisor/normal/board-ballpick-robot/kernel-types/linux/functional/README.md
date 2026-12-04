# Ubuntu 客户机启动与功能检查

Ubuntu 功能用例提供一套可交互的启动配置。在同一个 Linux Shell 中可分别执行瑞芯微 RK3588 芯片适配检查和 Ubuntu 基础功能检查，各项按自己的结果判定。

## 1. 准备与启动

### 1.1 核对并准备板卡文件

在开发主机进入 `tgoskits` 目录。已有预置镜像时，可通过下面的命令连接板卡串口，在板卡原生 Ubuntu 的 Shell 中检查文件。命令使用已配置的默认板卡服务。

```bash
cargo xtask board connect --board-type BallPick-Robot
```

```sh
ls -lh /guest/linux/orangepi-5-plus /guest/rootfs-aarch64-orangepi-jammy-0.img
```

| 板卡原生 Ubuntu 上的文件 | 用途 |
| --- | --- |
| `/guest/linux/orangepi-5-plus` | AxVisor 读取并加载的 Ubuntu 客户机内核 |
| `/guest/rootfs-aarch64-orangepi-jammy-0.img` | AxVisor 交给客户机的可写 ext4 磁盘镜像，客户机从 `/dev/vda` 挂载根文件系统，并执行 `/sbin/init` |

文件缺失或需要更新时，在 `tgosimages` 仓库按 [客户机镜像构建说明](../../README.md#构建和部署镜像) 生成同批内核和根盘。保持板卡串口连接，在板卡执行 `ip -br addr` 查看原生 Ubuntu 的 IP，并执行 `df -h /guest` 核对空间。开发主机另开一个终端，替换实际产物路径、板卡 IP 和 SSH 用户名后上传。

```bash
scp '<内核产物路径>' '<根盘产物路径>' 'orangepi@<板卡IP>:~/'
```

回到板卡原生 Ubuntu 的 Shell，在登录用户目录执行以下命令。上传文件名如果不同，替换命令中的源文件名，目标路径保持与客户机配置一致。替换已有文件前先备份。

```sh
cd ~
sudo install -D -m 0644 orangepi-5-plus /guest/linux/orangepi-5-plus
sudo install -m 0644 rootfs-aarch64-orangepi-jammy-0.img /guest/rootfs-aarch64-orangepi-jammy-0.img
sync
ls -lh /guest/linux/orangepi-5-plus /guest/rootfs-aarch64-orangepi-jammy-0.img
```

完成文件核对后，按 `Ctrl+A`，松开后按 `x` 退出原生 Ubuntu 的串口连接。执行 Ubuntu 基础功能测试时，板卡上联网络还需提供 DHCP、DNS、到 `www.baidu.com` 的访问以及可用的 Ubuntu 软件源。芯片适配使用的 `uname`、`cat` 和 `lscpu` 均在客户机内运行。

### 1.2 进入 Ubuntu 客户机

1. 在开发主机进入 `tgoskits` 目录，执行以下命令编译并启动 AxVisor。

   ```bash
   cargo xtask axvisor board \
     --config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/functional/build-aarch64-unknown-none-softfloat.toml \
     --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/configs/linux-uboot-shell.toml
   ```

   [构建配置](build-aarch64-unknown-none-softfloat.toml) 选择 `Error` 日志级别并引用 [Ubuntu 客户机配置](../../configs/linux.toml)。[交互配置](../../configs/linux-uboot-shell.toml) 让 Ubuntu 随 AxVisor 自动启动，并保留串口供后续操作。使用其他板卡服务时，可向启动和连接命令追加 `--server <服务地址> --port <端口>`。

2. 看到 `axvisor:/$` 后，执行 `vm list` 确认 Ubuntu 客户机为 `running`，再执行 `vm console 1` 进入客户机的 Linux Shell。

   ```text
   vm list
   vm console 1
   ```

   等到 Ubuntu 完成串口自动登录并进入 Linux Shell 后，再输入下一节的命令。若 `vm list` 未显示 `ubuntu` 为 `running`，先保存 AxVisor 启动输出，核对上面的两份启动配置和板卡文件。

## 2. 手工检查

按 [启动步骤](#12-进入-ubuntu-客户机) 进入 Ubuntu 客户机，执行所选测试并记录输出。

### 2.1 瑞芯微 RK3588 芯片适配测试

1. 在 Ubuntu 的 Linux Shell 依次执行以下命令并记录输出。

   ```sh
   uname -a
   cat /proc/cpuinfo
   cat /proc/device-tree/compatible
   lscpu
   ```

   | 命令 | 记录内容 |
   | --- | --- |
   | `uname -a` | 客户机正在运行的 Linux 内核版本和架构 |
   | `cat /proc/cpuinfo` | 客户机枚举到的处理器和 CPU 标识 |
   | `cat /proc/device-tree/compatible` | 客户机设备树提供的兼容标识。标识以 NUL 分隔，如需逐行查看，可执行 `tr '\0' '\n' < /proc/device-tree/compatible` |
   | `lscpu` | 客户机可见的 CPU 架构、数量和拓扑摘要 |

2. 确认四条命令均成功执行并有对应输出。按 `Ctrl+X`，松开后按 `h` 返回 AxVisor，执行 `vm list` 确认 Ubuntu 客户机仍为 `running`。要继续 Ubuntu 基础功能检查时，执行 `vm console 1` 进入客户机。只执行芯片适配时，按 `Ctrl+A`，松开后按 `x` 释放板卡。

### 2.2 Ubuntu 基础功能测试

检查客户机中的 CPU 信息读取、VirtIO 网络通信、文件读写和软件包安装。

#### 查看 CPU 信息

读取客户机内核提供的处理器信息。

```sh
cat /proc/cpuinfo
```

确认命令成功执行，并可读取处理器信息。

#### 测试网络

执行 `ip -4 addr show dev eth0` 查看 VirtIO 网卡的 IPv4 地址。若没有 IPv4 地址，依次启用网卡和请求 DHCP 地址，再用第一条命令确认已取得地址。

```sh
ip link set eth0 up
dhclient -1 eth0
```

然后 ping 百度。收到回复后按 `Ctrl+C` 结束，记录发送、接收和丢包统计。若提示域名解析失败，先用 `ip route` 确认默认路由，再核对板卡上联提供的 DNS。

```sh
ping www.baidu.com
```

#### 测试文件读写

选一个未使用的测试文件名，写入内容后读回。下例应输出 `Hello, Ubuntu!`。

```sh
echo 'Hello, Ubuntu!' > /root/ubuntu-test.txt
cat /root/ubuntu-test.txt
rm /root/ubuntu-test.txt
```

#### 用 APT 安装软件包

先用 `date -u` 查看客户机时间。若时间不准，在构建机运行 `date -u '+%Y-%m-%d %H:%M:%S'`，把输出填入客户机的 `date -u -s '<当前 UTC 时间>'`。用 `dpkg -s hello` 记录软件包的安装状态。当前串口用户是 root，直接运行以下命令。等 `apt-get update` 成功后再安装。

```sh
apt-get update
apt-get install -y --reinstall hello
hello
```

索引更新和安装均应成功，`hello` 应输出 `Hello, world!`。如果 `hello` 是本次新装的，测试后执行 `apt-get purge -y hello`。自动用例从板卡服务获取当前时间，使用临时软件源和缓存，并按测试前的安装状态清理。

## 3. 结束测试

Ubuntu 基础功能测试完成文件和软件包操作后，在客户机中执行 `sync` 和 `poweroff`，等客户机关机并返回 AxVisor 后按 `Ctrl+A`，松开后按 `x` 释放板卡。保存客户机输出和各检查项结果。

## 4. 自动运行 Ubuntu 功能测试

[板卡测试配置](board-ballpick-robot.toml) 自动执行 CPU、网络、文件读写和 APT 检查。以输出 `CASE_PASSED case=linux-functional` 且外层命令退出码为 0 判定通过。

```bash
cargo xtask axvisor app board -g normal -t board-ballpick-robot/kernel-types/linux/functional \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```
