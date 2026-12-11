# AxVisor Linux 直通客户机功能检查

## 测试用途

在目标板卡上通过 AxVisor 启动**单个直通 Linux 客户机**，由测试者进入客户机后手工执行命令，检查客户机启动、RK3588 NPU 驱动绑定、NPU 信息查询、YOLOv8 图片推理，以及 CPU 信息、网络 ping、文件读写和软件包安装等 Linux 基础功能是否可用。

Ubuntu 客户机随 AxVisor 自动启动。测试者进入客户机后手工执行检查命令，并按输出判断结果。

先准备板卡文件，再按 [启动](#启动) 进入客户机。可以单独执行 [NPU 驱动与设备信息](#linux-客户机-npu-驱动与设备信息测试) 或 [YOLOv8 图片推理](#npu-支持-yolov8-图片推理测试)，也可以在同一次启动中依次执行两项。

## 边界

本目录通过 `cargo xtask axvisor board` 显式加载 `configs/uboot-shell.toml`，进入交互串口。NPU 信息和图片推理两项检查共用这份启动配置。使用独立根盘和 VirtIO 网卡的 Ubuntu 功能测试见 [Ubuntu 客户机手工测试](../kernel-types/linux/functional/README.md)。

- 只验证链路可用：客户机启动、NPU 驱动绑定、信息/频点/负载可查询、NPU 能跑通一次 YOLOv8 图片推理、Linux 基础功能（cpuinfo / ping / 读写 / apt）可用。
- 不验证识别准确率，不与预设答案比对；未检测到目标时输出 `Detections: 0` 也算推理正常完成。
- 不修改 NPU 频率、不复位 NPU。
- 客户机为 `guest_type = "passthrough"` 单客户机，宿主设备在根基线之上**直通**（见 `configs/linux.toml` 中 `passthrough` 列表的语义说明），不是最小设备白名单。
- 功能检查的网络项依赖板卡所连网络：DHCP 可用、网关与外部 apt 镜像（repo.huaweicloud.com）可达。换网络环境时以现场实际为准。

## 运行前确认

板卡使用 `orangepi-5-plus.img.tar.xz` 对应的 Ubuntu 系统镜像。先在板卡原生 Ubuntu 上准备下表的文件和分区，再启动 AxVisor。

| 板卡上的位置 | 用途与来源 |
| --- | --- |
| `/guest/linux/orangepi-5-plus` | 标准镜像预置的客户机内核，由 AxVisor 读取。内核包含本用例所需的 RK3588 NPU 驱动支持 |
| `/dev/mmcblk0p2` | 板卡原生 Ubuntu 所在的根分区。客户机通过物理存储直通直接挂载该分区 |
| `/guest/axvisor/npu/rknn-yolov8-image/` | 仅 YOLOv8 推理需要。预先放入脚本、AArch64 程序、运行库、模型和测试图片。客户机启动后从同一位置读取 |

直通客户机配置会直接从板卡根分区启动 Ubuntu 和串口登录服务。这套配置启动时无需另行部署 Ubuntu 根盘文件或 `initramfs.cpio`。

### YOLOv8 推理包

执行图片推理前，按 [推理包构建与板卡部署](rknn-yolov8-image/README.md#编译运行包) 将程序、运行库、模型和测试图片部署到板卡的 `/guest/axvisor/npu/rknn-yolov8-image/`。

### 启动前核对

首次部署或更换板卡时，在开发主机进入 `tgoskits` 目录，连接板卡原生 Ubuntu 的串口。命令使用已配置的默认板卡服务。若指定其他服务，连接、部署与启动需使用同一块板卡。

```bash
cargo xtask board connect --board-type BallPick-Robot
```

进入板卡原生 Linux 后，确认内核文件和根分区。执行图片推理时一并检查推理包目录。

```bash
ls -lh /guest/linux/orangepi-5-plus
findmnt -no SOURCE,FSTYPE /
# 运行 YOLOv8 时执行：
ls /guest/axvisor/npu/rknn-yolov8-image/
```

确认内核文件存在、根分区与 [客户机配置](configs/linux.toml) 中的 `root=/dev/mmcblk0p2` 一致。若原生系统用 UUID 引用根分区，用 `lsblk -f` 核对实际设备。执行 YOLOv8 时，另确认已安装推理包；包缺失时先完成上一节链接中的部署流程。核对完成后，按 `Ctrl+A`，松开后按 `x` 退出原生 Ubuntu 串口，再启动 AxVisor。

### 配置说明

本目录的 `configs/linux.toml` 为客户机分配 2 GiB 内存，通过物理存储直通，以 `root=/dev/mmcblk0p2` 挂载板卡 Ubuntu 根分区。
[robot-real-linux/linux-smp1-emmc.toml](../robot-real-linux/linux-smp1-emmc.toml) 则通过 VirtIO 块设备挂载
`/guest/rootfs-aarch64-orangepi-jammy-0.img`，客户机使用 `root=/dev/vda`，宿主仍使用 `/dev/mmcblk0p2`。
两种场景的客户机根盘映射不同，不能互相照搬 `root=`。两者均使用标准内核路径
`/guest/linux/orangepi-5-plus`；换板时先从原生 Linux 核对根设备，再调整相应配置的 `cmdline`。

`configs/linux.toml` 的 `devices.passthrough` 决定直通范围，改之前先分清 `guest_type` 与选择器的关系。`guest_type = "passthrough"` 时，空 `passthrough` 列表与写 `/` 等价，都启用“宿主可直通设备减去基线始终剥掉的 PCI 主桥”这根基线，写在 `/` 旁边的具体路径叠加在基线上；列表只有具体路径、不含 `/` 时退化为精确选择、不含基线；`guest_type = "virtualized"` 则从无物理设备起步，`passthrough` 只接受具体路径。

选择器边界由 `axvmconfig` 的 `GuestDevices::validate` 与 `axvm` 的 `setup_guest_fdt_from_vmm` 共同约束。在含 `/` 的根基线模式下，只点名某个 PCI 主桥下的端点、却不点名该主桥会被拒绝，因为客户机只能通过主桥的配置空间枚举端点，整桥保留会连带暴露它的其他端点，报错会指出具体选择器和要补点名的主桥；列表不含 `/` 的纯具体路径精确模式保持原有语义，不受这条限制。`virtualized` 客户机在 `passthrough` 写 `/`，以及任何 `guest_type` 在 `disabled` 写 `/`，都会被拒绝；`disabled` 需点名具体设备。要从无物理设备起步，用 `guest_type = "virtualized"` 加空 `passthrough`，而不是在 `passthrough` 里删掉 `/`。

默认启动和连接命令使用已配置的板卡服务。使用其他服务时，向两条命令追加 `--server <服务地址> --port <端口>`。同一服务管理多块同类板卡时，可按 [板卡管理](../../../../../docs/docs/build/board.md) 核对目标板卡，确保文件部署到了实际运行用例的板卡。

## 启动

在开发主机进入 `tgoskits` 目录，执行以下命令编译并启动 AxVisor。

```bash
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/linux-guest-checks/configs/build.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/linux-guest-checks/configs/uboot-shell.toml
```

[构建配置](configs/build.toml) 使用 `Error` 日志级别并引用直通客户机配置。[交互配置](configs/uboot-shell.toml) 选择捡球机器人板卡，启动 AxVisor 时自动拉起 Ubuntu。

看到 `axvisor:/$` 后，执行 `vm list` 确认 Ubuntu 客户机为 `running`，再进入客户机的 Linux Shell。

```text
vm list
vm console 1
```

等到 Ubuntu 串口显示 Linux 登录界面或已进入 Shell。若出现 `login:`，用板卡原生 Ubuntu 的账号登录，后续 `sudo` 命令也使用该账号的权限。以下测试命令均在客户机内执行。完成所选测试后，按 [结束步骤](#结束) 退出会话。

## Linux 客户机 NPU 驱动与设备信息测试

进入 Ubuntu 客户机的 Linux Shell 后，依次查看 NPU 的设备信息目录、绑定的驱动、支持频点和各核心当前负载。

```sh
ls /sys/class/devfreq/fdab0000.npu/
readlink -f /sys/class/devfreq/fdab0000.npu/device/driver
cat /sys/class/devfreq/fdab0000.npu/available_frequencies
sudo cat /sys/kernel/debug/rknpu/load
```

| 检查 | 查看输出 |
| --- | --- |
| 列出设备信息目录 | 能看到 `device`、`available_frequencies` 等 devfreq 属性，说明客户机暴露了 NPU 的 devfreq 接口 |
| 解析驱动链接 | 输出 `/sys/bus/platform/drivers/RKNPU`，确认设备已绑定驱动 |
| 读取支持频点 | 输出以 Hz 为单位的频率列表，记录当前系统提供的频点 |
| 读取各核心负载 | 输出 `NPU load` 和各核心的百分比，空闲时可以为 `0%` |

设备目录、驱动链接、频点和逐核负载均符合对应检查时通过。若设备目录不存在，先确认进入的是本页启动的直通客户机，再检查客户机 `dmesg` 中的 `RKNPU` 初始化信息。

如果负载文件无法读取，用以下命令查看 debugfs 是否挂载。

```sh
findmnt -M /sys/kernel/debug -t debugfs
```

确认尚未挂载时，在客户机内挂载一次，再重新查询负载。

```sh
sudo mount -t debugfs debugfs /sys/kernel/debug
sudo cat /sys/kernel/debug/rknpu/load
```

已挂载但仍无法读取时，记录实际报错及 `sudo dmesg | grep -i rknpu` 的输出。继续检查驱动是否成功初始化并导出逐核负载接口。

## NPU 支持 YOLOv8 图片推理测试

1. 在客户机中执行 `ls /guest/axvisor/npu/rknn-yolov8-image/`，核对脚本、`lib/`、`model/` 和 `images/` 可见。默认图片在 `images/picture1.jpg`。目录缺失时，按 [部署步骤](rknn-yolov8-image/README.md#部署到捡球机器人平台) 在板卡原生 Ubuntu 中补齐。
2. 在同一个 Linux Shell 执行脚本，用配套模型在直通 NPU 上处理包内图片。脚本自行定位模型和运行库，可以从任意工作目录调用。

   ```sh
   sudo /guest/axvisor/npu/rknn-yolov8-image/yolov8_demo.sh
   echo $?
   ```

3. 记录每张图片的 `Status`、检测类别、置信度、检测框坐标和耗时。处理汇总应显示 `Processed` 和 `Passed` 等于输入图片数，`Failed: 0`，末尾有 `YOLO_IMAGE_LIST_SUCCESS` 和 `success`，退出码为 `0`。检测数量按实际输出记录，`Detections: 0` 也可完成推理。默认结果记录在串口文本中。

推理包选项和输出示例见 [YOLOv8 图片推理包](rknn-yolov8-image/README.md#结果判定)。

## 直通客户机 Linux 基础功能检查

进入客户机（`vm console 1`）后逐项执行。网络检查使用 `configs/linux.toml` 中的 `pci=nomsi`，通过 PCIe 控制器的 INTx 路径接收网卡链路中断。缺少该参数时，r8125 可能因收不到链路变化中断而显示 `NO-CARRIER`，此时接口拿不到地址，ping 会报 `Network is unreachable`。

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

等客户机关机并回到 AxVisor Shell。若仍在客户机串口界面，按 `Ctrl+X`，松开后按 `h` 返回。执行 `vm list` 确认 Ubuntu 已停止，再按 `Ctrl+A`，松开后按 `x` 释放板卡。

## 判定边界

各项独立判定。设备信息测试检查 RKNPU 绑定及信息接口可读，图片推理测试检查 RKNN 运行时、模型和驱动能否协同完成推理，Linux 基础功能测试检查 CPU 信息读取、直通网口通信、根文件系统读写和软件包安装。

网络功能检查使用 `pci=nomsi` 所选的 INTx 路径。推理结果记录图片处理是否完成，频点、负载、识别结果和耗时按实测填写。
