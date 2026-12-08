# AxVisor StarryOS 单客户机捡球应用

本应用在 RK3588 板卡上启动单个 StarryOS 客户机，由客户机通过 USB 摄像头采集图片、
使用 NPU 推理，并通过 SoC UART6 驱动车轮和机械臂。宿主启动、手工检查与
自动用例共用本目录的构建和客户机配置。

## 1. 应用用途

本例运行板端已有的完整捡球程序，持续完成网球识别、靠近、抓取、寻找收集桶和放球。USB 摄像头为 `0ac8:0346`，Feetech 执行器总线连接 SoC UART6。

### 1.1 控制链路

运行包使用 `FEETECH_DEV=/dev/ttyS6` 打开执行器串口。设备节点出现后，用 `test-feetech`
扫描验证电机回包。程序在同一客户机中执行感知和控制，无需 Zephyr 或 IVSHMEM 对端。

### 1.2 运行条件

运行前核对本机真实标定，准备待捡网球和收集桶，并留出车轮与机械臂活动空间。
完整程序持续寻找并处理下一颗球，实际动作取决于摄像头识别结果和现场环境。

## 2. 运行前确认

宿主继续使用板卡的 `/dev/mmcblk0p2`，客户机通过 VirtIO 块设备挂载
`/guest/rootfs-aarch64-orangepi-jammy-1.img`，StarryOS 使用 `root=/dev/vda` 选择这块虚拟根盘。
切换板卡前，在原生 Linux 中核对宿主根设备、内核、镜像和程序目录。

### 2.1 客户机内核

自动 `app board` 入口通过 [smoke/guest-builds.toml](smoke/guest-builds.toml) 的 `host_prepare`
在构建宿主前编译当前源码的客户机，失败时停止该用例。人工使用交互配置前，需从
工作站的 TGOSKits 仓库根目录使用独立的 [configs/starry-guest-build.toml](configs/starry-guest-build.toml)
构建客户机。该配置保留机器人所需的功能项，启用 VirtIO 块驱动，并设置
`log = "Error"`、`max_cpu_num = 1`：

```bash
cargo xtask starry build \
  --config apps/axvisor/normal/board-ballpick-robot/robot-real-starry/configs/starry-guest-build.toml \
  --smp 1
```

[guest.toml](guest.toml) 直接引用工作站产物
`target/aarch64-unknown-none-softfloat/release/starryos.bin`，宿主构建会将其打包进
initramfs，无需覆盖板端 `/guest/starry/`。修改客户机源码后，交互流程重新执行上述构建
和宿主启动；自动入口会先完成同一构建，不依赖其他 CI 任务残留的内核产物。

### 2.2 机器人运行包

客户机镜像内 `/home/orangepi/robot/aka-rk3588-single` 应包含 `bin/tennis`、`lib/`、`models/`、
`config/` 和 `run_single_pick.sh`。客户机镜像还需提供 `/usr/bin/setsid`（支持 `--fork`、`--wait`、`--ctty`）。`config/` 使用这台机器的标定与控制参数，
运行沿用现有文件；缺少资源时先报告缺项，不通过覆盖标定或替换系统库绕过错误。

在原生 Linux 中只读核对复制来源；镜像准备步骤见 2.3 节：

```bash
findmnt -n -o SOURCE,FSTYPE /
lsusb -d 0ac8:0346
ls -l /home/orangepi/robot/aka-rk3588-single/bin/tennis
ls -l /home/orangepi/robot/aka-rk3588-single/run_single_pick.sh
ls /home/orangepi/robot/aka-rk3588-single/config
```

程序、脚本、运行库、模型与标定均准备好后释放原生 Linux 会话，再运行 AxVisor。
无需向板端复制宿主或客户机内核；运行器通过会话加载本地构建的宿主。

运行包取自版本化上游发布包 [aka-rk3588 single-v0.1.0](https://github.com/bullhh/aka-rk3588/releases/tag/single-v0.1.0)，
部署前先核对发布归档与原始脚本的校验值。两个客户机镜像中已有的 `run_single_pick_ci_once.sh` 应支持
UART6 就绪判定，即等待 USB 摄像头 `0ac8:0346` 与 `FEETECH_DEV=/dev/ttyS6` 同时就绪。仓库不随附该替换脚本，
按镜像的既有状态分两种情况处理：

- 运行包目录已存在：逐个离线挂载对应镜像（Linux 用 `jammy-0.img`，StarryOS 用 `jammy-1.img`；
  本应用为 `jammy-1.img`），挂载期间不得有客户机使用该镜像。只备份并替换
  `<挂载点>/home/orangepi/robot/aka-rk3588-single/run_single_pick_ci_once.sh`，保留该目录下的其他文件与
  `config/` 本机标定，`sync` 后卸载。此时不按 2.3 节重新部署整个目录。
- 首次制作镜像：按 [2.3 根盘镜像](#23-根盘镜像) 部署，并要求复制源
  `/home/orangepi/robot/aka-rk3588-single` 中的 `run_single_pick_ci_once.sh` 已经是 UART6 版本；
  复制源不满足该判定时，先在板端替换该脚本再执行 2.3 节。

### 2.3 根盘镜像

宿主独占 eMMC 及其文件系统，客户机仅访问自己的 ext4 镜像。
客户机配置的 `devices.disabled` 排除 `/mmc@fe2c0000` 和 `/mmc@fe2e0000`，
`devices.virtual` 使用现有 `virtio-blk` 文件后端提供根盘。StarryOS 的 `RootSelector` 将 `/dev/vda` 解析为第一块 VirtIO 磁盘。
客户机直通 USB 摄像头、NPU 和 UART6。

复用板端已有的客户机镜像，保留配套 Ubuntu 用户态、内核模块及 `/usr/bin/setsid`，
仅向镜像部署本机机器人运行包。Linux 使用 `jammy-0.img`，StarryOS 使用 `jammy-1.img`。
准备期间不得有客户机使用该镜像；在原生 Linux 中执行。运行包目录已存在时停止，
先核对其中的标定与程序，避免覆盖已有部署：

```sh
sudo sh -eu <<'ROOTFS'
image=/guest/rootfs-aarch64-orangepi-jammy-1.img
test -s "$image"
mount_dir=$(mktemp -d /tmp/ballpick-rootfs.XXXXXX)
trap 'mountpoint -q "$mount_dir" && umount "$mount_dir"; rmdir "$mount_dir"' EXIT
mount -o loop "$image" "$mount_dir"
mkdir -p "$mount_dir/home/orangepi/robot"
test ! -e "$mount_dir/home/orangepi/robot/aka-rk3588-single"
cp -a /home/orangepi/robot/aka-rk3588-single "$mount_dir/home/orangepi/robot/"
diff -qr /home/orangepi/robot/aka-rk3588-single "$mount_dir/home/orangepi/robot/aka-rk3588-single"
test -x "$mount_dir/usr/bin/setsid"
test -x "$mount_dir/home/orangepi/robot/aka-rk3588-single/bin/tennis"
sync
umount "$mount_dir"
ROOTFS
```

准备完成后确认 loop 挂载已卸载，再释放租约并启动 AxVisor。同一镜像不能同时由
原生 Linux loop 挂载和客户机写入，也不能提供给两个同时运行的客户机。
宿主仍可访问 `/guest`，但不得把正在使用的镜像再次挂载或覆盖。

## 3. 启动

工作站命令从 TGOSKits 仓库根目录执行，PATH 中应有 AArch64 musl 工具链。
交互和自动入口均从 TOML 读取 `board_type = "OrangePi-5-Plus-Robot-UART6"`，无需覆盖板型。

宿主与客户机配置不再显式指定设备树。板卡服务须为 `OrangePi-5-Plus-Robot-UART6` 提供启用了 UART6 的标准会话 DTB：
`/serial@feb90000`（UART6，`serial6`）的 `status` 须为 `okay`，并保留 UART2
`/serial@feb50000`（`serial2`）作为控制台。仓库未核验服务实际下发的设备树内容。
客户机配置保留 `dtb_load_addr`，不再设置 `dtb_path`，并在
`devices.passthrough` 中另列 `/aliases`，以保留客户机设备树中的 `serial2` 与 `serial6` 名称。

### 3.1 启动宿主

交互配置 [configs/uboot-shell.toml](configs/uboot-shell.toml) 不注入客户机检查命令，
不设置终端总超时。直接指定本目录中的配置路径：

```bash
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/robot-real-starry/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/robot-real-starry/configs/uboot-shell.toml
```

`vm_configs` 打包 VM1 的配置，`axvisor.vm_start=1` 自动创建并启动它。
客户机通过 `/usr/bin/setsid --fork --wait --ctty /bin/sh -i` 创建带控制终端的交互会话，
使 Ctrl+C 能向前台应用发送 SIGINT；`--wait` 让 PID 1 等待该会话，避免其提前退出。
客户机资源为1 vCPU，MPIDR `0x00`，256 MiB 低地址内存及 2 GiB 高地址内存。宿主和客户机依赖同一份会话 DTB，
`uboot_cmd` 在启动时初始化执行器串口。

### 3.2 进入客户机

看到 `axvisor:/$` 后，确认 VM1 为 `running`，再接入控制台：

```text
vm list
vm console 1
```

等待 `root@starry:~#` 后再输入业务命令。`Ctrl+X` 后按 `h` 返回宿主，`Ctrl+A` 后按 `x`
结束工作站串口会话；外层交互命令返回 0 只表示会话正常结束。

## 4. 运行捡球程序

在客户机中确认运行包可访问，再启动完整捡球程序。运行前确认没有其他程序占用摄像头
或执行器串口。

### 4.1 检查运行环境

在客户机 Shell 中执行，确认程序和模型存在，根盘中的真实标定可读：

```sh
test -x /home/orangepi/robot/aka-rk3588-single/bin/tennis
test -x /home/orangepi/robot/aka-rk3588-single/run_single_pick.sh
test -s /home/orangepi/robot/aka-rk3588-single/models/tennis.rknn
ls /home/orangepi/robot/aka-rk3588-single/config
```

任一检查失败时先核对客户机镜像和镜像内的部署目录。StarryOS 使用 root Shell，脚本从包内 `lib/` 加载运行库。

### 4.2 执行完整捡球程序

在同一客户机 Shell 中进入程序目录并启动：

```sh
cd /home/orangepi/robot/aka-rk3588-single
./run_single_pick.sh /dev/ttyS6 0
```

`/dev/ttyS6` 选择执行器串口，`0` 指定摄像头索引。脚本加载包内运行库和模型，
启动 `bin/tennis`，持续执行识别、靠近、抓球和放球流程，直到人工停止或发生不可恢复错误。

## 5. 运行现象

机器人识别到网球后靠近并抓取，再寻找收集桶并放球，随后继续寻找下一颗球。观察实际
识别结果、车轮运动和机械臂动作；没有检测到目标时，按现场画面与程序日志判断状态。

## 6. 结束

需要结束时在客户机控制台按 `Ctrl+C`，等待程序退出并确认车轮停止，再执行 `sync`。
应返回 `root@starry:~#` 并能继续执行命令；若启动提示 `job control turned off`，
先核对是否使用了本目录更新后的 `guest.toml`，以及根文件系统中 `setsid` 是否可用。
随后按 `Ctrl+X`、`h` 返回 AxVisor，
按 `Ctrl+A`、`x` 结束串口并等待运行器释放租约。包含物理设备直通的客户机应按板级
复位流程重新运行，不用 `vm stop/reset/delete` 代替 USB、DMA 和设备状态回收。

运行复用现有程序和标定，程序可能在运行目录产生图片等输出。

## 7. 自动测试

CI 使用 `FEETECH_DEV=/dev/ttyS6 ./run_single_pick_ci_once.sh 28.0` 执行有限流程，检查两个性能窗口、执行器反馈
和安全停止；`28.0` 是测试帧率门槛。该流程用于测试，可能使用模拟球就绪条件。
需要运行自动测试时，按测试要求架空车轮，并从工作站仓库根目录执行：

```bash
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/robot-real-starry
```

测试先匹配启动器最终的 `[ROBOT_CI] RESULT=PASS attempts=1/2`，再等待
`ROBOT_CHECK_EXIT=0`。后者只在启动器正常返回且 `sync` 完成后输出；任一步非零退出
都会输出非零状态并使检查失败，等待受配置中的 900 秒总超时约束。不能只凭发送了
`sync` 命令就结束会话。上述标记和外层退出码为 0 同时满足才通过，仍不代表实际
抓球成功。自动测试期间不要同时运行完整捡球程序。

## 8. 配置说明

交互配置与自动配置分别负责人工会话和自动判定，使用同一份宿主构建输入及客户机定义：

| 文件 | 作用 |
| --- | --- |
| [build-aarch64-unknown-none-softfloat.toml](build-aarch64-unknown-none-softfloat.toml) | 构建 AxVisor 并打包 VM1 配置 |
| [guest.toml](guest.toml) | 客户机内核、独立根盘、CPU、内存和设备分配 |
| [configs/starry-guest-build.toml](configs/starry-guest-build.toml) | 单 CPU StarryOS 客户机构建，Error 日志及机器人功能项 |
| [configs/uboot-shell.toml](configs/uboot-shell.toml) | 保留人工串口会话，不注入业务命令 |
| [smoke/guest-builds.toml](smoke/guest-builds.toml) | 自动用例在宿主构建前准备专用 StarryOS 客户机内核 |
| [smoke/board-orangepi-5-plus-robot-real-starry.toml](smoke/board-orangepi-5-plus-robot-real-starry.toml) | 板型、启动参数、自动业务命令与结果判定 |

AxVisor Nightly 的 `test-orangepi-5-plus-robot-real-axvisor-starryos` 调用本应用，修改控制入口、
板端资源路径或通过条件时，需同步核对自动配置和本文档。
