# AxVisor Linux 直通客户机功能检查

## 测试用途

在目标板卡上通过 AxVisor 启动**单个直通 Linux 客户机**，由测试者进入客户机后手工执行命令，检查客户机启动、RK3588 NPU 驱动绑定、NPU 信息查询、YOLOv8 图片推理，以及 CPU 信息、网络 ping、文件读写和软件包安装等 Linux 基础功能是否可用。

Ubuntu 客户机随 AxVisor 自动启动。测试者进入客户机后手工执行检查命令，并按输出判断结果。

本目录是**直通单 Linux 客户机**这一场景的检查集合，后续检查（如 syslitest 等）继续加在本页的并列章节中；同一份 `configs/` 服务全部章节。

## 边界

本目录是手工应用，通过下文的 `cargo xtask axvisor board` 显式加载 `configs/uboot-shell.toml`。`discover_board_runtime_configs()` 会递归匹配 `board-*.toml`，因此手工配置特意避开这个命名前缀，防止进入自动测试发现流程。通用组名枚举仍可能包含 `linux-guest-checks`，但 `cargo xtask axvisor test board --list` 不会列出本目录的用例；显式指定 `-g linux-guest-checks` 会报告没有板卡测试用例，不能据此判定手工检查通过。

- 只验证链路可用：客户机启动、NPU 驱动绑定、信息/频点/负载可查询、NPU 能跑通一次 YOLOv8 图片推理、Linux 基础功能（cpuinfo / ping / 读写 / apt）可用。
- 不验证识别准确率，不与预设答案比对；未检测到目标时输出 `Detections: 0` 也算推理正常完成。
- 不修改 NPU 频率、不复位 NPU。
- 客户机为 `guest_type = "passthrough"` 单客户机，宿主设备在根基线之上**直通**（见 `configs/linux.toml` 中 `passthrough` 列表的语义说明），不是最小设备白名单。
- 功能检查的网络项依赖板卡所连网络：DHCP 可用、网关与外部 apt 镜像（repo.huaweicloud.com）可达。换网络环境时以现场实际为准。

## 运行前确认

板卡根文件系统使用标准镜像 `orangepi-5-plus.img.tar.xz`，镜像中已提供
`/guest/linux/orangepi-5-plus`，直接复用，不复制、不改名。
本用例直接挂载板卡 Ubuntu 根分区，不加载初始内存盘；标准 `initramfs.cpio` 会进入独立的 BusyBox Shell。
Linux 版本为 `6.1.99-rockchip-rk3588`，支持本用例所需的 NPU 驱动与直通设备。
YOLOv8 推理包不在标准镜像中，执行场景 2 前需要按下面步骤编译和放置。

### 首次准备

以下步骤只准备额外的 YOLOv8 软件，不重新准备客户机内核。

#### YOLOv8 推理包

在工作站仓库根目录执行以下命令编译，再把产物整个目录放到板卡的 `/guest/axvisor/npu/` 下。

```bash
cd apps/axvisor/normal/board-ballpick-robot/linux-guest-checks/rknn-yolov8-image
./build.sh
```

编译成功时脚本最后一行打印 `Runtime package: .../install/rknn-yolov8-image`。确认产物内容：

```bash
ls install/rknn-yolov8-image/
# 期望：README.md  images  lib  licenses  model  rknn_yolov8_images  yolov8_demo.sh
```

传输时先在另一个工作站终端连接板卡原生 Linux，并保持会话：

```bash
cargo xtask board connect --board-type <板卡类型> --server <服务地址> --port <端口>
```

在板卡 Shell 执行 `ip -br addr` 查看 IP。会话释放会给板卡断电，传输期间不要退出，
也不要同时运行 `axvisor board` 申请同一块板卡。

`/guest/` 归 root 所有，`orangepi` 用户写不进去，所以先落到 `/tmp` 再由 root 移动：

在刚才编译推理包的工作站终端中，先返回仓库根目录，再打包和传输：

```bash
cd "$(git rev-parse --show-toplevel)"
tar czf /tmp/rknn-yolov8-image.tar.gz -C apps/axvisor/normal/board-ballpick-robot/linux-guest-checks/rknn-yolov8-image/install rknn-yolov8-image

cat /tmp/rknn-yolov8-image.tar.gz | ssh orangepi@<板卡IP> 'cat > /tmp/rknn-yolov8-image.tar.gz'
```

在持有板卡原生 Linux 连接的终端中执行，`sudo` 按提示输入板卡密码：

```sh
sudo mkdir -p /guest/axvisor/npu
sudo tar xzf /tmp/rknn-yolov8-image.tar.gz -C /guest/axvisor/npu
sudo chmod -R a+rX /guest/axvisor/npu/rknn-yolov8-image
ls /guest/axvisor/npu/rknn-yolov8-image/
rm /tmp/rknn-yolov8-image.tar.gz
sync
```

确认包含 `images`、`lib`、`model`、`rknn_yolov8_images` 和 `yolov8_demo.sh`。
更新推理包前先保存已有包，再解压覆盖；标准客户机文件保持原位置。

### 启动前核对

首次部署或更换板卡时，在板卡原生 Linux 中确认资产和根分区。环境没变时可直接到「启动」。

```bash
cargo xtask board connect --board-type <板卡类型> --server <服务地址> --port <端口>
```

进入板卡 Linux 后执行：

```bash
ls -l /guest/linux/orangepi-5-plus
ls /guest/axvisor/npu/rknn-yolov8-image/   # 场景 2 用
lsblk -o NAME,FSTYPE,SIZE                  # 确认 Linux 根分区设备名
cat /proc/cmdline                          # 确认 root= 与本配置一致
```

### 配置说明

本目录的 `configs/linux.toml` 为客户机分配 2 GiB 内存，通过物理存储直通，以 `root=/dev/mmcblk0p2` 挂载板卡 Ubuntu 根分区。
[robot-real-linux/linux-smp1-emmc.toml](../robot-real-linux/linux-smp1-emmc.toml) 则通过 VirtIO 块设备挂载
`/guest/rootfs-aarch64-orangepi-jammy-0.img`，客户机使用 `root=/dev/vda`，宿主仍使用 `/dev/mmcblk0p2`。
两种场景的客户机根盘映射不同，不能互相照搬 `root=`。两者均使用标准内核路径
`/guest/linux/orangepi-5-plus`；换板时先从原生 Linux 核对根设备，再调整相应配置的 `cmdline`。

`configs/linux.toml` 的 `devices.passthrough` 决定直通范围，改之前先分清 `guest_type` 与选择器的关系。`guest_type = "passthrough"` 时，空 `passthrough` 列表与写 `/` 等价，都启用“宿主可直通设备减去基线始终剥掉的 PCI 主桥”这根基线，写在 `/` 旁边的具体路径叠加在基线上；列表只有具体路径、不含 `/` 时退化为精确选择、不含基线；`guest_type = "virtualized"` 则从无物理设备起步，`passthrough` 只接受具体路径。

选择器边界由 `axvmconfig` 的 `GuestDevices::validate` 与 `axvm` 的 `setup_guest_fdt_from_vmm` 共同约束。在含 `/` 的根基线模式下，只点名某个 PCI 主桥下的端点、却不点名该主桥会被拒绝，因为客户机只能通过主桥的配置空间枚举端点，整桥保留会连带暴露它的其他端点，报错会指出具体选择器和要补点名的主桥；列表不含 `/` 的纯具体路径精确模式保持原有语义，不受这条限制。`virtualized` 客户机在 `passthrough` 写 `/`，以及任何 `guest_type` 在 `disabled` 写 `/`，都会被拒绝；`disabled` 需点名具体设备。要从无物理设备起步，用 `guest_type = "virtualized"` 加空 `passthrough`，而不是在 `passthrough` 里删掉 `/`。

`configs/uboot-shell.toml` 不含 `server`/`port`，板卡连接参数由每条启动或连接命令显式传入：`--board-type <板卡类型> --server <服务地址> --port <端口>`，不依赖全局默认配置。

本页所有启动和连接命令都显式指定板卡类型、服务地址和端口。同一环境里可能存在多台板卡服务，各自挂载的板卡和预置资源不同；使用同一组参数才能持续连接目标板卡，参数含义见 [板卡管理](../../../../../docs/docs/build/board.md)。

## 启动

在构建机的 TGOSKits 根目录启动交互会话。

```bash
cargo xtask axvisor board \
  -c apps/axvisor/normal/board-ballpick-robot/linux-guest-checks/configs/build.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/linux-guest-checks/configs/uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

看到 `axvisor:/$` 后，执行 `vm list` 确认 Ubuntu 客户机为 `running`，再进入客户机的 Linux Shell。

```text
vm list
vm console 1
```

检查结束后按 `Ctrl+X`，松开后按 `h` 返回 AxVisor。执行 `vm list` 确认 Ubuntu 客户机仍为 `running`，再按 `Ctrl+A`，松开后按 `x` 退出串口会话并释放板卡。各功能项按实际输出独立判定。

## 场景 1：NPU 可用性检查

在客户机里逐条执行，看输出就行。都是只读查询，不改频率、不复位 NPU。

**NPU 认出来了没有：**

```bash
ls /sys/class/devfreq/fdab0000.npu/
```

能列出内容就说明驱动绑上了、devfreq 节点注册成功。正常长这样：

```text
available_frequencies  device  max_freq  power        trans_stat
available_governors    governor  min_freq  subsystem    uevent
cur_freq               load      name      target_freq
```

**绑的是哪个驱动：**

```bash
ls -l /sys/class/devfreq/fdab0000.npu/device/driver
```

`device/driver` 是指向驱动的符号链接，箭头后面就是驱动名：

```text
lrwxrwxrwx 1 root root 0 ... /sys/class/devfreq/fdab0000.npu/device/driver -> ../../../bus/platform/drivers/RKNPU
```

**支持哪些频点：**

```bash
cat /sys/class/devfreq/fdab0000.npu/available_frequencies
```

一行正整数，单位 Hz：

```text
300000000 400000000 500000000 600000000 700000000 800000000 900000000 1000000000
```

数量按实际内核配置来，**不要求固定**。

**当前负载：**

```bash
sudo cat /sys/kernel/debug/rknpu/load
```

三个核各给一个百分比，空闲时都是 `0%`：

```text
NPU load:  Core0:  0%, Core1:  0%, Core2:  0%,
```

某些驱动把零负载显示成空格加 `%`，也是有效的零值。

**想看驱动加载过程**可以加一条：

```bash
dmesg | grep -i rknpu
```

### 判定

四项都看得到才算通过：NPU 节点列得出来、驱动名是 `RKNPU`、频点非空、负载读得出三个核。

任一项看不到都**不算通过**，但不一定就是硬件坏了——权限不足、`/sys/kernel/debug` 没挂载都会让输出缺失。负载那条读不出来时，先确认 debugfs：

```bash
mount | grep debugfs
```

没有输出就是没挂载，挂上再重试：

```bash
sudo mount -t debugfs debugfs /sys/kernel/debug
```

## 场景 2：推理检查

在客户机里手动执行本应用自带的 YOLOv8 推理包（编译与放置见「首次准备」），确认 RKNN 运行时、模型和驱动能在这一镜像上协同完成一次前向推理。

```bash
sudo /guest/axvisor/npu/rknn-yolov8-image/yolov8_demo.sh
```

直接运行时使用包内自带的 `images/`。可以在脚本后加客户机中的图片目录，也可以用 `sudo YOLO_MIN_CONFIDENCE=50` 调整阈值。目录路径含空格时加引号。

```bash
sudo /guest/axvisor/npu/rknn-yolov8-image/yolov8_demo.sh /path/to/images
```

通过条件：输出末尾出现 `YOLO_IMAGE_LIST_SUCCESS`，紧跟一行 `success`。

预期现象（节选，数值以现场返回为准）：

```text
========== NPU YOLOv8 Image Inference ==========
Model: .../model/yolov8.rknn
Input directory: .../images
Images: 1
Confidence: 25.0%
NPU core: 0

[1/1] .../images/picture1.jpg
Image size: 640 x 640
Detections: 1
ID  Class ID  Class            Confidence  Box (left, top, right, bottom)
1   0         person            75.00%    (1, 2, 30, 40)
Status: PASS

========== Test Summary ==========
Processed: 1
Passed: 1
Failed: 0
YOLO_IMAGE_LIST_SUCCESS
success
0
```

空目录、模型初始化失败、图片解码或推理失败都返回非零且不打印 `success`；单张图片失败后继续处理其余图片并计入失败数。替换图片不需要重新编译，改程序则需要重新编译并重新拷贝。

包内细节（编译选项、sysroot、产物清单、源码构成）见 [rknn-yolov8-image/README.md](rknn-yolov8-image/README.md)。

## 场景 3：Linux 功能检查

进入客户机（`vm console 1`）后逐项执行。**网络三项依赖 `configs/linux.toml` cmdline 里的 `pci=nomsi`**：AxVM 宿主后端未接入物理 PCI MSI/ITS 分配，直通网卡必须走 PCIe 控制器的 INTx 级联；缺该参数时 r8125 收不到链路变化中断，接口永远是 `NO-CARRIER`，表现为 ping 报 `Network is unreachable`（实为无地址）。

网络在客户机里由 NetworkManager 自动配置（和板卡原生 Linux 相同）：启动约 1 分钟内 `r8125: enP3p49s0: link up`、DHCP 完成。若等了一段时间仍无地址，可手动触发，`sudo` 按提示输入板卡密码：

```bash
sudo nmcli -w 45 device connect enP3p49s0
```

### 功能项 1：CPU 信息

```bash
cat /proc/cpuinfo
```

通过条件：能列出处理器信息；`processor` 条目数与配置的 `cpu_num` 一致（本配置为 1）。

### 功能项 2：ping 测试网络

执行 `ip -br addr` 查看客户机地址，执行 `ip route` 查看 `default via` 后面的网关地址，再用实际地址替换 `<网关 IP>`。

```bash
ip -br addr
ip route
ping -c 3 <网关 IP>
```

`enP3p49s0` 应取得 IPv4 地址，ping 网关应收到 3 个回复。若网卡未上线，可用 `cat /sys/class/net/enP3p49s0/carrier` 查看物理链路，输出 `1` 表示有载波。

### 功能项 3：文件读写

```bash
echo axvisor-guest-rw > /tmp/rw-check.txt
cat /tmp/rw-check.txt
```

通过条件：`cat` 原样返回写入内容。完成后执行 `rm /tmp/rw-check.txt` 清理本次文件。

### 功能项 4：apt 软件包安装

先查看 `hello` 是否已安装并记录结果，便于测试后恢复原状态：

```sh
dpkg-query -W -f='${Status}\n' hello
```

更新在线索引，重新安装并运行示例包，逐条等待命令完成：

```sh
sudo apt-get update
sudo apt-get install -y --reinstall hello
hello
```

通过条件：索引更新和安装均成功，`hello` 输出 `Hello, world!`。
测试前未安装时，执行 `sudo apt-get purge -y hello` 清理本次安装；原本已安装时保留。

### 判定

功能项 1–4 独立判定。网络或软件包安装失败时，先核对 `configs/linux.toml` 的内核参数中是否有 `pci=nomsi`，再检查 DHCP、网关和镜像源。可用 `cargo xtask board connect` 进入板卡原生 Linux，执行相同的命令进行对照。

## 结束

先在客户机内正常关机：

```bash
sync
sudo poweroff
```

等客户机停止后退出 AxVisor，再按 `Ctrl+A` 后按 `x` 释放串口会话。不要在客户机根分区仍读写时直接断电。

## 判定边界

本页通过只说明**客户机能启动，且 NPU 被 Linux 驱动识别并暴露信息节点**（场景 1）、RKNN 运行时 / 模型与驱动能在这一镜像上协同完成一次前向推理（场景 2），以及**直通环境下 Linux 基础功能可用**（场景 3：CPU 信息可查、物理网卡有载波可 ping 通网关、根文件系统可读写、apt 可拉取安装软件包）。

它**不代表**识别准确率达标、DMA 长稳、性能达标，也不代表宿主侧虚拟化路径已被充分覆盖。场景 3 的网络项在 INTx（`pci=nomsi`）模式下验证；AxVM 将来接入物理 PCI MSI/ITS 分配后，可在去掉该参数的配置下另行复测。
