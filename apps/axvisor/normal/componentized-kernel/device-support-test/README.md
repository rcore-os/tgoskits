# 设备支持能力测试

在 RK3588 Orange Pi 5 Plus 上启动一台 Ubuntu 虚拟机，在同一个串口终端内依次操作四类虚拟设备。每项都要看到对应设备并完成实际操作。四项全部通过，即满足「支持设备类型 ≥ 4 种（网络、存储、串口、总线）」。

| 设备类型 | AxVisor 提供的设备 | Linux 客户机中的通过判据 |
| --- | --- | --- |
| 串口 | UART16550 | 通过 `/dev/ttyS0` 输入命令并收到内核信息 |
| 网络 | VirtIO-Net | `eth0` 绑定 `virtio_net`，取得 IPv4 地址并收到 ICMP 回复 |
| 存储 | VirtIO-Blk | 在 `virtio_blk` 驱动的 `/dev/vda` 文件系统写入文件并读回相同内容 |
| 总线 | 虚拟 PCI 主桥和内存测试设备 | 枚举到 `1234:5678`，读出配置空间信息，向 BAR2 写入数据后独立读回一致 |

## 1. 启动并进入客户机

已部署的板卡直接执行本节。更换板卡或准备工具请先看第 3 节。板卡需接入能通过 DHCP 获取 IPv4 地址、解析域名并访问测试目标的网络。共用的 Ubuntu 根盘可写，启动前应确保其他虚拟机和原生 Linux 均已卸载这份镜像。

在测试机的仓库根目录执行以下命令。将占位符替换为板型、板卡服务器地址和端口，实测板型为 `BallPick-Robot-Real`。

```sh
case_dir=apps/axvisor/normal/componentized-kernel/device-support-test
cargo xtask axvisor board \
  --config "$case_dir/build-aarch64-unknown-none-softfloat.toml" \
  --board-config "$case_dir/uboot-shell.toml" \
  --board-type '<board-type>' \
  --server '<board-server>' \
  --port '<board-port>'
```

[构建配置](build-aarch64-unknown-none-softfloat.toml) 启用宿主网卡和 eMMC 驱动，AxVisor 日志级别为 Error。[启动配置](uboot-shell.toml) 在 AxVisor 启动后自动启动 VM1。[客户机配置](linux.toml) 指定公共内核和根盘，设备直通列表为空，四种设备均通过 `[[devices.virtual]]` 配置。

看到 `axvisor:/$` 后，在 AxVisor 中输入以下命令，将终端连接到 VM1 的虚拟串口。

```sh
vm console 1
```

等待 Ubuntu 自动登录并显示 root 提示符。第 2 节的所有命令都在这个 Linux Shell 中手动执行。三个 PCI 工具已安装到系统命令路径，可从任意目录调用。

## 2. 手动验收

### 2.1 串口收发

```sh
tty
uname -a
```

`tty` 显示当前 Shell 使用的终端，应为 `/dev/ttyS0`。`uname -a` 输出当前内核版本和 CPU 架构。输入命令和接收结果分别验证了串口的两个传输方向。内核版本按实际启动结果记录。

### 2.2 网络收发

```sh
readlink -f /sys/class/net/eth0/device/driver
ip -br -4 addr show eth0
ping -c 4 www.baidu.com
```

1. `readlink -f` 展开网卡的驱动链接，路径末尾应为 `virtio_net`。
2. `ip` 以简要格式显示 `eth0` 的 IPv4 地址和链路状态，应看到 `UP` 和地址。
3. `ping -c 4` 向指定域名发送 4 个 ICMP 回显请求。查看回复和末尾统计，记录实际的发送数、接收数和丢包率。若没有收到回复，检查 `ip route` 中的默认网关、DNS 和外网连接。

如果域名解析暂时失败，可用 `resolvectl query www.baidu.com` 检查 DHCP 提供的 DNS，并在地址分配完成后重试原命令。不要改写公共根盘的 DNS 配置。

### 2.3 存储读写

```sh
readlink -f /sys/block/vda/device/driver
findmnt -no SOURCE,FSTYPE -T /root
(
    set -e
    test "$(findmnt -no SOURCE -T /root)" = /dev/vda
    file=$(mktemp /root/device-support.XXXXXX)
    trap 'rm -f -- "$file"' EXIT
    echo hello > "$file"
    sync "$file"
    cat "$file"
    test "$(cat "$file")" = hello
    rm "$file"
    test ! -e "$file"
    trap - EXIT
    echo STORAGE_OK
)
```

1. 第一条命令确认块设备驱动为 `virtio_blk`。`findmnt` 显示存放测试文件的文件系统，预期为 `/dev/vda ext4`。
2. `mktemp` 在根盘创建唯一的临时文件，避免覆盖已有文件。`echo` 写入 `hello`，`sync` 将该文件的数据刷新到存储设备。
3. `cat` 读回的内容应为 `hello`，最后删除本次临时文件，确认打印 `STORAGE_OK`。

### 2.4 虚拟 PCI 总线

#### 枚举设备和读取配置空间

```sh
lspci -Dnn
setpci -d 1234:5678 VENDOR_ID DEVICE_ID
lspci -vv -d 1234:5678
```

- `lspci -Dnn` 列出含域号的完整 PCI 地址、设备类别以及数字 ID。实板输出示例如下。
- `setpci` 按厂商和设备 ID 选中端点，直接读取配置空间中的两个寄存器，应依次输出 `1234` 和 `5678`。
- `lspci -vv` 查看资源分配，确认 `Region 2` 是大小为 `64K` 的内存窗口。地址由系统分配。首次访问时可能同时显示 `Mem-` 和 `[disabled]`，表示资源已分配，设备尚未启用。

```text
0000:00:00.0 Class [0500]: Device [1234:5678]
```

`0000:00:00.0` 依次表示域、总线、设备和功能号。`0500` 表示 RAM 内存控制器。[虚拟设备模型](../../../../../components/virtualization/axvm/src/configured/devices/pci_memory_test.rs) 定义了测试用厂商 ID `0x1234`、设备 ID `0x5678` 和 64 KiB 的 BAR2。配置中的 `model = "pci-memory-test"` 选择此模型，`id = "pci-memory0"` 仅用于标识配置中的设备实例。

#### 启用设备并读写 BAR2

确认上一步只有一个匹配的测试设备，再将下面的地址替换为它的实际地址。仅操作本测例的虚拟内存设备。

```sh
dev=/sys/bus/pci/devices/0000:00:00.0
cat "$dev/vendor" "$dev/device" "$dev/class"
```

确认依次输出 `0x1234`、`0x5678`、`0x050000` 后继续。若不一致，停止操作并检查 PCI 地址。

```sh
enabled=$(cat "$dev/enable")
if [ "$enabled" = 0 ]; then echo 1 > "$dev/enable"; fi
lspci -vv -d 1234:5678
pcimem "$dev/resource2" 0x100 w 0x12345678
pcimem "$dev/resource2" 0x100 w
if [ "$enabled" = 0 ]; then echo 0 > "$dev/enable"; fi
```

1. `enable` 是设备启用计数。仅在计数为 0 时写入 1，读回结束后仅撤销本次启用操作。再次查看 `lspci`，确认 `Control` 中出现 `Mem+`，且 `Region 2` 的 `[disabled]` 消失后再读写。
2. `resource2` 是 Linux 暴露给用户态的 BAR2 资源文件。`pcimem` 将其映射到进程地址空间，在偏移 `0x100` 处按 `w` 指定的 32 位宽度写入 `0x12345678`，并立即回读。
3. 第二次执行 `pcimem` 省略写入值，新进程重新打开同一设备，只读取相同偏移。比较两条命令输出的关键行。

```text
Written 0x12345678; readback 0x12345678
0x0100: 0x12345678
```

现场可将写入值换为 `0x88888888`，再执行两条命令，确认独立读回的值随之改变。本项验证虚拟 PCI 总线的设备发现、配置空间访问和设备内存读写，不覆盖 PCIe 物理链路速率或带宽。

### 2.5 结束演示

演示后终端仍停留在 Ubuntu，可继续操作。需要释放板卡时，在 Ubuntu 中执行 `poweroff`，等待根盘卸载并看到 `VM[1] stopped`。回到 AxVisor 后按 **Ctrl+A**，松开后按 **x**，等待测试机终端恢复。

## 3. 公共镜像和工具部署

### 3.1 文件放置规则

板卡原生 Ubuntu 的 eMMC 根分区保存两份公共文件。兼容的 Linux 测例可在各自的虚拟机配置中引用同一路径，按顺序运行。工具安装在根盘镜像内部，其他使用这份根盘的测例也能直接调用。

| 文件所在位置 | 路径 | 用途 |
| --- | --- | --- |
| 板卡 eMMC | `/componentized-kernel/guest/linux/7.1.0-rc2-ivshmem+` | 按实际内核版本命名的 ARM64 Image |
| 板卡 eMMC | `/componentized-kernel/guest/rootfs-aarch64-orangepi-jammy.img` | 客户机通过 VirtIO-Blk 挂载的 Ubuntu 22.04 ext4 根盘 |
| 客户机根盘内部 | `/usr/local/bin/lspci`、`/usr/local/bin/setpci`、`/usr/local/bin/pcimem` | 枚举 PCI 设备、读取配置寄存器、访问设备内存 |

本测例没有需要常驻的专属测试数据。其他用例的专属文件仍放在 `/componentized-kernel/guest-tests/<用例目录>/`。裸机对照的虚拟化开销测试要求客户机与裸机的内核构建一致，并直通 eMMC 根分区，保留该测试的原配置。

### 3.2 更换板卡时准备镜像

在板卡原生 Ubuntu 的 root Shell 中操作。已有上述文件时跳过复制。以下示例使用实测板卡上的源文件，执行前确认源根盘已卸载、状态正常，并留出至少 3.1 GiB 的空间。

内核需要内建 `PCI`、`PCI_HOST_GENERIC`、`SYSFS`、`VIRTIO_MMIO`、`VIRTIO_NET`、`VIRTIO_BLK`、`EXT4_FS`、`SERIAL_8250` 和 `SERIAL_8250_CONSOLE`。实测板卡的 `/guest/linux/orangepi-5-plus` 缺少通用 PCI 主桥驱动，所以下面选用已包含该驱动的内核。该 Image 的 `text_offset` 为 0，加载地址和入口均为 `0x40200000`。根盘应支持串口 ttyS0 自动登录和 eth0 DHCP。

```sh
df -h /
grep -aoE 'Linux version [^ ]+' /guest/ivshmem/robot-benchmark/linux/Image
```

确认版本为 `7.1.0-rc2-ivshmem+` 后执行以下命令。使用其他版本时，按实际版本命名并同步核对 [linux.toml](linux.toml) 中的路径、加载地址和入口。复制命令使用 `-n` 保留已存在的目标文件。

```sh
guest=/componentized-kernel/guest
mkdir -p "$guest/linux"
cp -n /guest/ivshmem/robot-benchmark/linux/Image "$guest/linux/7.1.0-rc2-ivshmem+"
cp -n --sparse=always /guest/rootfs-aarch64-orangepi-jammy-0.img "$guest/rootfs-aarch64-orangepi-jammy.img"
```

### 3.3 首次安装或更新 PCI 工具

已能在客户机内执行 `command -v lspci setpci pcimem` 且工具版本满足要求时跳过本节。首次安装只需修改公共根盘一次。

在测试机上准备 `curl`、`make`、`xz-utils`、`gcc-aarch64-linux-gnu`、`libc6-dev-arm64-cross` 和 `binutils-aarch64-linux-gnu`。从仓库根目录运行 [build-tools.sh](build-tools.sh)，脚本下载固定版本的 [pciutils](https://cdn.kernel.org/pub/software/utils/pciutils/) 和 [pcimem](https://github.com/billfarrow/pcimem/tree/09724edb1783a98da2b7ae53c5aaa87493aabc9b)，校验源码 SHA-256，交叉编译三个静态 ARM64 程序并打包。

```sh
case_dir=apps/axvisor/normal/componentized-kernel/device-support-test
"$case_dir/build-tools.sh" /tmp/device-support.tar.gz
```

将工具包传入**正在运行的 Ubuntu 客户机**，例如从测试机使用下面的命令。替换为可登录的用户名和客户机 `eth0` 的 IPv4 地址。若客户机未启用 SSH，也可通过其他文件传输方式复制该包。

```sh
scp /tmp/device-support.tar.gz '<用户名>@<客户机IP>:/tmp/device-support.tar.gz'
```

在客户机的 root Shell 中执行以下命令。核对工具包的 SHA-256 与构建脚本输出一致，确认包内仅有 `bin/lspci`、`bin/setpci`、`bin/pcimem`。

```sh
sha256sum /tmp/device-support.tar.gz
tar -tzf /tmp/device-support.tar.gz
```

执行以下命令安装工具。更新时会替换 `/usr/local/bin` 下同名文件。安装完成后，`command -v` 应分别显示三个程序的绝对路径。

```sh
(
    set -eu
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    tar -xzf /tmp/device-support.tar.gz --no-same-owner -C "$tmp"
    install -d /usr/local/bin
    install -m 0755 "$tmp/bin/lspci" "$tmp/bin/setpci" "$tmp/bin/pcimem" /usr/local/bin/
)
command -v lspci setpci pcimem
```

核对安装结果后删除客户机中的临时包 `/tmp/device-support.tar.gz`。三个工具随根盘保留，之后正常启动即可直接执行第 2 节。
