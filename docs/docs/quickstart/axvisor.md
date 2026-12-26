---
sidebar_position: 3
sidebar_label: "Axvisor"
title: "Axvisor 快速上手"
---

# Axvisor 快速上手

命令写法说明：在仓库根目录执行时，本文中的 `cargo axvisor ...` 是 `.cargo/config.toml` 的 `[alias]` 提供的快捷写法，等效于 `cargo xtask axvisor ...`；两者调用同一个 `tg-xtask` 程序。本文保留下面的短写法。

Axvisor 通过板卡配置确定目标架构和平台特性。Build TOML 的 `vm_configs` 只把客户机资源打包到 `/guest/builtin` 并建立启动索引；宿主启动参数 `axvisor.vm_start=<id>[,<id>...]` 决定开机创建哪些客户机，缺少该参数时保持零个 VM。`cargo axvisor config ls` 列出配置名称，`cargo axvisor defconfig BOARD_NAME` 写入默认构建配置，后续 `cargo axvisor qemu` 沿用该配置。

第一次上手建议只完成 AArch64 QEMU 主线：先按 1.1 进入 AxVisor 管理台，再按下文“客户机启动实验”运行一台客户机。1.2 至 1.4 是其他架构的差异说明。

```mermaid
flowchart LR
  A[cargo axvisor config ls] --> B[cargo axvisor defconfig board]
  B --> C[cargo axvisor qemu]
  C --> D{单次启动通过?}
  D -- 是 --> E[测试套件]
  D -- 否 --> F[检查环境 / Guest 资产]
  F --> A
```

## 1. QEMU

四种架构使用相同的三步流程：查看配置、选择 QEMU 板卡配置、构建并启动。配置文件定义 target、Axvisor feature 和 builtin VM 资源列表；需要开机客户机时，应在 QEMU 宿主 `-append` 或等效 `cmdline` 中加入 selector。客户机 TOML 的 `[kernel].cmdline` 只传给客户机内核。

### 1.1 AArch64

`qemu-aarch64` 使用 `aarch64-unknown-none-softfloat` target，默认启用 `ax-driver/nvme`。

```bash
cargo axvisor config ls
cargo axvisor defconfig qemu-aarch64
cargo axvisor qemu
```

启动成功后，QEMU 控制台会在内核日志和 AxVisor banner 之后显示管理台欢迎信息：

```text
Welcome to AxVisor Shell!
Type 'help' to see available commands
...
axvisor:/$
```

这时输入 `echo AXVISOR_HOST_READY` 应看到同名输出，输入 `vm list` 应看到 `No virtual machines found.`。默认 `qemu-aarch64` 的 `vm_configs` 为空，QEMU 配置也没有 `axvisor.vm_start`。

看到 `axvisor:/$` 只说明 AxVisor 宿主启动成功，还不能说明客户机启动成功。按 `Ctrl+A`，松开后再按 `x` 可以退出 QEMU。

### 1.2 RISC-V 64

`qemu-riscv64` 使用 `riscv64gc-unknown-none-elf` target，默认启用 `ax-driver/nvme` 和 `sstc`。

```bash
cargo axvisor config ls
cargo axvisor defconfig qemu-riscv64
cargo axvisor qemu
```

### 1.3 x86_64

`qemu-x86_64` 使用 `x86_64-unknown-none` target，默认启用 `web-ui`、`ax-driver/nvme` 和 `ax-driver/intel-net`。

```bash
cargo axvisor config ls
cargo axvisor defconfig qemu-x86_64
cargo axvisor qemu
```

### 1.4 LoongArch64

LoongArch64 路径依赖 LVZ 虚拟化扩展，必须使用专用的 [QEMU-LVZ](https://github.com/Hengyu-Yu/QEMU-LVZ)，不能使用标准 `qemu-system-loongarch64`。该预设默认启用 `ax-driver/nvme`。

```bash
cargo axvisor config ls
cargo axvisor defconfig qemu-loongarch64
cargo axvisor qemu
```

完成 `defconfig` 后，后续命令通常不需要重复传入 `--target` 或 `--arch`。切换架构时重新执行以上三步即可。

## 2. 客户机启动实验

构建配置里的 `vm_configs` 只负责准备客户机资源，实际开机启动哪些客户机由宿主启动参数 `axvisor.vm_start` 决定。例如，如果构建配置的 `vm_configs` 列出了 VM 1 和 VM 2 的配置，在 QEMU 宿主 `-append` 或等效 `cmdline` 中加入 `axvisor.vm_start=1,2`，开机时才会创建并启动这两台客户机；只写 `axvisor.vm_start=1` 时只启动 VM 1；完全不写时保持零个客户机。

阶段一没有配置客户机，所以不会自动创建 VM。下面运行仓库已经维护的 AArch64 客户机用例：它的 `guest-builds.toml` 会先构建 ArceOS 客户机，用例的构建配置包含 `vm_configs`，QEMU 配置的 `-append` 包含 `axvisor.vm_start=1`，运行时还会自动进入 `vm console 1` 并检查完成标志。

```bash
cargo xtask axvisor test qemu \
  --arch aarch64 \
  --test-case qemu/aarch64/virtio-blk-test
```

首次运行需要准备或下载依赖与镜像，耗时可能较长。成功时关键输出包含：

```text
prepare source guest: arceos-virtio-blk-test
...
ARCEOS_VIRTIO_BLK_PASS
```

`ARCEOS_VIRTIO_BLK_PASS` 由客户机中的测试程序输出。它先初始化 VirtIO 块设备，写入一个扇区，flush 后再读回并校验一致才会打印这一行，因此它同时证明了客户机已经运行并执行了程序。只看到宿主欢迎信息或构建成功不能替代这个标志。

U-Boot 和 Board 测试不属于普通 QEMU 快速上手的必做步骤。它们通常需要实体开发板、稳定供电、UART 串口、网线、U-Boot、可访问的 TFTP 服务，以及配套的客户机内核和 initramfs。

## 3. U-Boot 测试

需要验证 U-Boot 启动链路时，使用 `test uboot`。它沿用默认板测发现范围，并根据 `--board` 和 `--guest` 选择对应的 `board/<板卡>/<客户机>/board-<板卡>.toml`。例如 OrangePi 5 Plus 上的 Linux 启动配置名为 `board-orangepi-5-plus.toml`。

当前 `test uboot` 已维护的板型组合示例：

```bash
cargo xtask axvisor test uboot --board orangepi-5-plus --guest linux
cargo xtask axvisor test uboot --board phytiumpi --guest linux
cargo xtask axvisor test uboot --board roc-rk3568-pc --guest linux
```

### 3.1 OrangePi 5 Plus 的本地准备

以 OrangePi 5 Plus 的 Linux 客户机为例。运行前需要板卡供电、UART0 串口连接、连接板卡与宿主机的网线、能够进入的 U-Boot，以及板卡可访问的 TFTP 服务。项目示例中的串口为 `/dev/ttyUSB0`、波特率为 `1500000`；设备路径只是示例，要按自己的电脑确认。

如果 Windows 用户能在 PuTTY 中看到 U-Boot，但 WSL 中找不到 `/dev/ttyUSB0`，需要通过 USBIPD 把 USB 串口交给 WSL。先在管理员 PowerShell 中查看并绑定设备，再附加到 WSL：

```powershell
# 管理员 PowerShell：查看设备并绑定，BUSID 必须是 usbipd list 显示的实际值
usbipd list
usbipd bind --busid <BUSID>

# 普通 PowerShell：附加到 WSL
usbipd attach --wsl --busid <BUSID>
```

完成附加后，在 WSL 中确认串口设备、检查访问权限并打开串口：

```bash
# WSL
ls -l /dev/ttyUSB*
sudo usermod -aG dialout "$USER"
picocom -b 1500000 /dev/ttyUSB0
```

加入 `dialout` 组后要重新进入 WSL 会话才会生效。看到 U-Boot 输出和 `=>` 后，按 `Ctrl+A`，松开后按 `Ctrl+X` 退出 `picocom`；运行 `test uboot` 前必须关闭串口终端，否则会争用同一个串口。

`test uboot` 用 `--uboot-config` 读取串口和网络配置。不传时使用仓库根目录的 `.uboot.toml`；文件不存在时自动生成，默认只有 `/dev/ttyUSB0`、波特率 `115200` 和串口传输。OrangePi 示例需要自己的波特率和网络设置，可在 `tmp/orangepi-5-plus-uboot.toml` 创建配置：

```toml
serial = "/dev/ttyUSB0"
baud_rate = "1500000"

[net]
interface = "<运行 xtask 的宿主机上能访问板卡的网卡名>"
```

完整启动前，可以先验证板卡能否下载文件。把一个非空的小文件 `tftp-smoke.txt` 放到 TFTP 服务实际读取的根目录，在 U-Boot 的 `=>` 中执行：

```text
printenv ipaddr
setenv serverip <板卡可达的宿主机地址>
tftpboot ${loadaddr} tftp-smoke.txt
```

出现非零的 `Bytes transferred = ...` 并回到 `=>`，只说明 TFTP 链路可用；它还不能证明 FIT 格式、Axvisor 或客户机启动成功。若报 `TFTP error` 或超时，先检查 `serverip`、TFTP 根目录和实际监听地址。

排错说明：
1. U-Boot 地址和 Linux 地址不要混用。 DHCP 在不同启动阶段可能给出不同 IP。测 TFTP 用 U-Boot 当前的 `ipaddr`；SSH 登录 Linux 客户机用它自己启动后显示的地址，不能直接把 Windows、WSL 或 U-Boot 的地址套过去。
2. WSL 的 TFTP 服务可能收不到板卡的请求。如果板卡的 `serverip` 指向 Windows 的 WLAN 地址，而 TFTP 服务只在 WSL 内启动，Windows 不会自动把局域网进入的 UDP 流量转到 WSL。可以把 TFTP 服务运行在 Windows 主机，或者配置正确的转发。`tftpboot` 超时不应直接归因于 AxVisor 或 Linux 客户机内核。

### 3.2 运行与分阶段判定

OrangePi 的 Linux VM 配置 `platforms/examples/axplat-dyn/axvisor/configs/vms/orangepi-5-plus/linux-smp1.toml` 至少需要两项客户机资源：

- `${env:AXVISOR_GUEST_ASSETS}/linux/orangepi-5-plus`：Linux 客户机内核；
- `${env:AXVISOR_GUEST_ASSETS}/linux/initramfs.cpio`：客户机 initramfs。

根据这两个文件所在的位置，选择下面两种准备方式中的一种。

#### 3.2.1 使用构建机上的资产

如果两个文件放在运行 `cargo xtask` 的构建机上，先把 `AXVISOR_GUEST_ASSETS` 设置为包含 `linux/` 的本地绝对目录，再检查文件：

```bash
export AXVISOR_GUEST_ASSETS="/absolute/path/to/orangepi-assets"
test -s "$AXVISOR_GUEST_ASSETS/linux/orangepi-5-plus"
test -s "$AXVISOR_GUEST_ASSETS/linux/initramfs.cpio"
```

两条检查都应成功。打包时，工具会读取存在的这两个本地文件并把它们放入宿主 initramfs 的 `/guest/builtin` 资源包。对 `test uboot` 来说，如果缺失的是绝对路径，打包不会立即失败，而会把它当作外部路径保留，直到板端准备 rootfs 校验时才明确报错；因此上面两条 `test -s` 是构建机上提前确认本地资产是否齐全的步骤。

#### 3.2.2 使用板端 rootfs 已预置的资产

如果官方板卡镜像或板端 rootfs 已经包含这两个文件，应在板卡 Linux 或镜像准备环境中确认它们存在且非空：

```bash
test -s /guest/linux/orangepi-5-plus
test -s /guest/linux/initramfs.cpio
```

在构建机上只需设置资产根：

```bash
export AXVISOR_GUEST_ASSETS=/guest
```

这种情况下不要在构建机上执行 `test -s "$AXVISOR_GUEST_ASSETS/linux/..."`。`/guest` 位于板端磁盘，通常不存在于构建机；工具会保留这个绝对路径，并在板端准备 rootfs 时校验文件。文件缺失时会在该板端校验阶段明确报错。

#### 3.2.3 运行测试

按上面一种方式设置好 `AXVISOR_GUEST_ASSETS` 后，在仓库根目录运行：

```bash
cargo xtask axvisor test uboot \
  --board orangepi-5-plus \
  --guest linux \
  --uboot-config tmp/orangepi-5-plus-uboot.toml
```

`--uboot-config` 指向刚才创建的本地串口和网络配置；用例本身使用 `test-suit/axvisor/board/orangepi-5-plus/linux/board-orangepi-5-plus-linux.toml`，由其中的 `cmdline`、`shell_check_steps` 等字段驱动启动与检查。

判断依据如下：

| 观察到的结果 | 说明了哪个阶段 |
| --- | --- |
| 宿主编译成功，客户机内核和 initramfs 已准备 | 构建和打包成功 |
| TFTP 传输完成，或串口 `loady` 完成 | 镜像已传输到板卡，还不能证明 AxVisor 已运行 |
| 出现 AxVisor 的 banner、`Welcome to AxVisor Shell!` 和 `axvisor:/$` | AxVisor 宿主启动成功 |
| 出现 `orangepi@orangepi5plus:~`，执行 `pwd && echo 'test pass'` 后输出独立一行 `test pass` | U-Boot、AxVisor 和 Linux 客户机完整链路成功 |

中间的 warning 不能单项判定成功。若匹配 `fail_regex`、检查超时或最终 `test pass` 没有出现，仍然算失败；最终以用例检查结果和命令退出码为准。

## 4. Board 测试

`test board` 依赖已有板级环境或 self-hosted runner。这里的命令按
test-suit 中的板卡名选择平台；指定 `--board` 后，会依次运行测试命名空间中匹配的
`board-*.toml` 测例。`test board` 不再扫描 `apps/axvisor/`，因此下面的 OrangePi
命令只运行测试套件中的匹配用例，不包含 PCIe 网卡直通应用。

当前 `test board` 使用板卡名：

```bash
cargo xtask axvisor test board --board orangepi-5-plus --test-case linux
cargo xtask axvisor test board --board rock-4d --test-case linux
```

应用使用独立的 `app` 入口。先列出应用，再运行 PCIe 网卡直通；`-t` 相对
`apps/axvisor/normal/`，实体板卡使用运行配置中的 `board_type`。运行前按
[PCIe 网卡应用说明](https://github.com/rcore-os/tgoskits/blob/dev/apps/axvisor/normal/board-ballpick-robot/pci-network/README.md)
准备内核、匹配模块和独立根盘，并按环境添加 `--server`、`--port`。

```bash
cargo xtask axvisor app list
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/pci-network/ping \
  --board ballpick-robot-linux
```

应用目录前缀选择、QEMU 入口和客户机构建准备规则见[测试与应用入口](../build/axvisor/test#8-应用入口)。

> Board 测试通常需要 self-hosted runner、串口服务器或物理板环境，本地普通开发机通常无法直接复现。
>
> ROCK 4D 的 Linux kernel 和 guest DTB 从板卡文件系统加载。首次运行、更新 BSP kernel 或修改 guest DTS 后，必须先按 [ROCK 4D Linux Guest](../build/axvisor/rock-4d) 构建并部署这两项资产。
