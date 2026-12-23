# Orange Pi 5 Plus Linux 与 Zephyr 双客户机场景

该场景在 SD 版 Orange Pi 5 Plus 上通过 Axvisor 同时运行 Linux 感知客户机和 Zephyr 控制客户机。Linux 使用 USB 摄像头和 RKNPU 生成感知结果，通过 `robot-ivshmem` 发送给 Zephyr；Zephyr 独占 UART6，负责底盘、机械臂和输入看门狗。仓库保留 SD 配置；eMMC 迁移要求见第6节。

## 1. 工作负载与资产

本场景按设备职责划分客户机，避免 Linux 和 Zephyr 同时操作同一外设。Axvisor 始终保留物理管理串口；启用网络 Shell 时还必须保留 RTL8125 及其宿主依赖。

### 1.1 客户机职责

两个客户机通过 `ivshmem-pci` group 9 交换数据，Linux 为 peer 0，Zephyr 为 peer 1。客户机名称来自各自 TOML 的 `base.name`，也用于网页窗格标题。

| 客户机 | 主要职责 | 关键设备 |
| --- | --- | --- |
| Linux | 摄像头采集、RKNPU 推理、发布感知结果 | `/usbdrd3_1`、RKNPU、根存储、`robot-ivshmem` |
| Zephyr | 接收感知结果、控制底盘和机械臂 | UART6 `/serial@feb90000`、`robot-ivshmem` |
| Axvisor | VM 管理、物理串口、可选网页控制台 | RTL8125、宿主 PCIe 路径 |

两个客户机都使用 A55。Linux 的一个 vCPU 固定在 CPU0：`phys_cpu_ids = [0x00]`
是客户机 MPIDR（宿主 A55-0 身份）；Zephyr 固定在 CPU2，`phys_cpu_ids = [0x200]`
是宿主 A55-2 身份。未配置 `phys_cpu_sets` 时，FDT 路径会按该身份从宿主 CPU 节点
解析出单核宿主亲和位图，因此不需要显式 `phys_cpu_sets`。性能门槛为 28 FPS，
不能以迁移 A76 代替性能修复。

Linux 配置保留 `clk_ignore_unused` 和 `pd_ignore_unused`，防止启动末尾的通用清理关闭其他系统仍在使用的资源。这两个参数不能阻止已绑定驱动主动复位设备或关闭时钟，因此不能代替第 2 节的设备所有权隔离。

### 1.2 客户机镜像

感知程序、Linux 内核及配套 BAR2 驱动、Zephyr 控制固件和 DTB 由 TGOSImages 与 AKA 提供。两端感知和控制程序须使用同一版 `ivshmem.h`，新产物须通过本场景的实板验收。

部署时在开发板的 AxVisor 宿主文件系统准备 `/guest/robot-dual/`。`guest.toml` 的 `kernel_path`、`ramdisk_path` 和共用的 Zephyr 配置指向这些板端文件。

```text
/guest/robot-dual/linux/Image
/guest/robot-dual/linux/initramfs.cpio
/guest/robot-ci/0.2.0/zephyr/orangepi-robot-control-sdk.bin
/guest/robot-ci/0.2.0/zephyr/orangepi-robot-control-sdk.dtb
```

Linux `dtb_load_addr` 为 `0xbfe0_0000`，在首段保留内存的末尾，低于次段的 initramfs 起点 `0xc000_0000`。Zephyr 共用的 `dtb_load_addr` 为 `0x47e0_0000`，在 128 MiB 客户机内存的末尾。

部署包使用最小的 `initramfs.cpio`，其中没有 `/init`。Linux 内核按 `guest.toml` 的 `root=` 挂载 SD 根分区，再启动该分区上的 `/sbin/init`。

Zephyr 控制镜像通过 `tgosimages` 的机器人应用入口构建，不从某个开发者的 AKA 工作目录
直接产出：

```bash
# 在 tgosimages 仓库根目录执行
./scripts/apps/aka-rk3588-zephyr.sh \
  --images-dir IMAGES/orangepi/dualguest-robot \
  --image-name orangepi-robot-control-sdk
```

对应产物为：

```text
IMAGES/orangepi/dualguest-robot/orangepi-robot-control-sdk.bin
IMAGES/orangepi/dualguest-robot/orangepi-robot-control-sdk.dtb
```

构建入口要求 `--images-dir` 指向新目录。把同一次构建的 `.bin` 和 `.dtb` 复制到板端 `/guest/robot-ci/0.2.0/zephyr/`。该 DTB 保留 ITS，由 AxVisor 填入运行时 PCI 主桥与 MSI 路由。

Linux 客户机内核需要内建 `CONFIG_PCI_HOST_GENERIC=y` 来枚举 AxVisor 的 ECAM 主桥，并启用 `CONFIG_PCI_MSI=y` 和 `CONFIG_ARM_GIC_V3_ITS_PCI=y`。Linux 根文件系统应包含同一构建的内核模块和 `ivshmem.ko`，以及 Linux 版感知程序、模型和运行脚本。

### 1.3 SD 存储约定

Linux 客户机使用 `guest.toml`，其根设备是 `/dev/mmcblk1p2`。ostool FIT
启动会绕过 SD 卡上的 `boot.scr`，因此 board 配置还会显式设置 AxVisor
宿主的 SD 根设备。宿主和 Linux 客户机中的 `mmcblk` 编号不能相互推导。

## 2. 网络 Shell

当前 SD 构建配置启用板载网络 Shell，用于同时观测 AxVisor、Linux 和 Zephyr。

### 2.1 启用开关

网络 Shell 需要 PCIe、RTL8125、统一的 `web` 和监听地址同时存在，当前构建
配置已按下列方式启用。只启用 `web` 而没有 PCIe 与 RTL8125 驱动时，
Axvisor 没有可用的实体管理网卡；只启用网卡驱动则不会发布网页服务。

```toml
features = [
  "ax-driver/rk3588-pcie",
  "ax-driver/realtek-rtl8125",
  "ax-driver/rockchip-sdhci",
  "ax-driver/rockchip-dwmmc",
  "web",
]

[env]
AXVM_HTTP_BIND = "0.0.0.0:8080"
```

统一的 `web` 功能发布 Axvisor、Linux 和 Zephyr 三个独立 WebSocket 字节流。服务没有 TLS 和认证，只能监听可信管理网络；不应把端口 `8080` 暴露到公共网络。

### 2.2 宿主资源隔离

Linux 使用 `guest_type = "passthrough"` 且 `passthrough = []`，因此从整板直通基线开始。AxVM 会自动移除 PCIe Host Bridge，但 PCIe PHY、USB 控制器和 USB/DP PHY 是设备树中的独立节点，不会因为 PCIe Bridge 被移除而自动消失。Linux 与 Axvisor 各自维护时钟和复位状态，无法协调同一真实硬件的所有权。

| 排除节点 | 保留给宿主的资源 | 原因 |
| --- | --- | --- |
| `/phy@fee00000`、`/phy@fee10000`、`/phy@fee20000`、`/phy@fee80000` | RK3588 PCIe PHY 集合 | 防止 Linux 重配或复位 Axvisor RTL8125 所在的 PCIe 链路 |
| `/usbdrd3_0` | 未用于机器人摄像头的 USB0 DWC3/OTG 控制器 | 防止 Linux 在启动和 USB gadget 服务阶段切换该实体控制器状态 |
| `/phy@fed80000` | USB0 使用的 USB3/DisplayPort Combo PHY | 防止 Linux 修改其 PLL、lane mux、GRF、时钟和批量复位状态 |

`/usbdrd3_0` 与 `/phy@fed80000` 是控制器和 PHY 的完整所有权单元，应同时排除。只移除控制器仍可能让独立 PHY 节点被驱动探测；只移除 PHY 会给 DWC3 留下不完整依赖。机器人摄像头实际连接在 `/usbdrd3_1/usb@fc400000`，上述隔离不影响摄像头、RKNPU、根存储、ivshmem 或 UART6。

即使以后关闭网络 Shell，也应保留 Linux TOML 中的这些排除项，避免同一场景
因网页功能开关改变实体设备所有权。

### 2.3 定位证据

受控 A/B 测试把问题分成两个阶段。未隔离时，Axvisor 先取得 DHCP 地址并发布网页，随后 Linux 启动使 HTTP、WebSocket 和 ICMP 永久失联；Linux、Zephyr 和物理串口仍继续运行，因此故障不在网页行编辑器或客户机网络栈。

第一阶段保护 PCIe PHY 后，网页能够越过 Linux 早期设备初始化，但仍在 systemd 的 `Manage USB device functions` 附近失联。继续把 `/usbdrd3_0` 与 `/phy@fed80000` 作为一组排除后，eMMC 和 SD 均完成 Linux 启动、三路 WebSocket 与完整机器人验收。当前证据确认的是设备组冲突；若需要定位到单个 CRU、GRF、复位或 IRQ 位，还需增加寄存器和中断状态采样。

迁移前的实测中，eMMC 在网页就绪后完成 300 次连续 HTTP `200` 探测，SD 完成 229 次连续 HTTP `200` 探测，均无永久失联。两块板上的 Linux 都完成 1860 次推理和 旧通道发送且丢包为零，Zephyr 完成一轮抓取、放置和看门狗停车验证。

## 3. 构建与启动流程

启动前确认机器人活动范围安全、SD CI 板卡空闲，并确认第 1.2 节列出的客户机启动资源已在板端宿主 `/guest` 提供（或构建机同名绝对路径存在）。

### 3.1 SD 构建

SD 使用 `guest.toml`，Linux 根设备为 `/dev/mmcblk1p2`。宿主根设备由 SD 板卡
配置的 U-Boot 参数另行指定。在标准 `tgoskits` 仓库根目录执行：

```bash
cargo xtask axvisor build \
  --arch aarch64 \
  --config test-suit/axvisor/board/orangepi-5-plus/robot/dual-linux-zephyr/build-aarch64-unknown-none-softfloat.toml
```

板卡执行环境使用本目录的 `board-orangepi-5-plus-dualguest-robot.toml`。实际上传和启动由
项目 CI 或部署环境的标准 board runner 完成；ostool 服务地址、端口和板卡租约不属于
仓库场景说明。

成功时 Linux 应从 `/dev/mmcblk1p2` 挂载根文件系统。不能根据宿主 U-Boot 使用的 `/dev/mmcblk0p2` 推断 Linux 客户机编号。

### 3.2 网页访问

网页由开发板上的 Axvisor 直接发布，不依赖运行 `cargo xtask` 的主机继续提供代理。启用网络 Shell 后，启动日志给出的 `web_console` 才是实际访问地址。

```text
Axvisor network ready:
  interface = eth0
  ipv4 = <board-ip>/24
  web_console = http://<board-ip>:8080/
```

浏览器应显示 Axvisor、Linux 和 Zephyr 三个窗格。若 Linux 启动后网页永久失联，首先核对 Linux TOML 的六个 `disabled` 节点，不要先通过绑核、增加网页线程或降低客户机日志量掩盖硬件所有权冲突。

## 4. 验收与退出

验收需要同时证明 Linux 感知、ivshmem 传输、Zephyr 控制和宿主网页服务；单独看到客户机登录提示符或网页首页不能证明完整场景可用。

### 4.1 机器人验收

在 Linux 中进入已安装的机器人运行包，按照第 5 节执行有限验收。
`STARRY_` 是感知程序沿用的日志前缀，不表示当前客户机是 StarryOS。

### 4.2 网络验收

启用网页时，应从同一管理网段持续访问 `/api/consoles`，并分别连接 `/ws/axvisor`、`/ws/vm-1` 和 `/ws/vm-2`。探测必须覆盖 Linux 完整启动和机器人脚本运行期，不能只在 Linux 启动前检查一次。

三路 WebSocket 应分别接受 Axvisor 命令、Linux shell 输入和 Zephyr shell 输入。HTTP 在短期高日志压力下可设置合理请求超时，但出现持续 `000`、ICMP 同时失联或所有 WebSocket 永久断开时，应按第 2.2 节检查实体设备所有权。

### 4.3 安全退出

Linux 与 Axvisor 使用同一实体根存储，结束测试前必须先刷新 Linux 文件系统，再释放板卡会话。直接断电可能造成 ext4 根文件系统损坏。

```text
Linux:   sync
Axvisor: vm stop 1
Axvisor: vm stop 2
Axvisor: exit
```

从 Linux 返回 Axvisor shell 时依次按 `Ctrl+X`、松开、再按 `h`。完成关闭后使用 `Ctrl+A`、松开、再按 `x` 退出 ostool 串口会话。

## 5. SD 双客户机 CI

这是 Linux + Zephyr 的实体板集成回归测试：检查内核或驱动更新后，是否出现
“能够启动，但摄像头/NPU 变慢、两客户机失联或执行器没完成动作”的问题。
这些真实设备与时序无法仅由主机单元测试证明。AxVisor 提供 ivshmem 和设备隔离，Linux
负责感知，Zephyr 独占 UART6，负责决策、底盘及机械臂。

Linux 登录 Shell 出现 `orangepi@orangepi5plus:~` 提示符后，由本目录的 board 配置运行：

```sh
sudo -n /home/orangepi/robot-ci/0.2.0/dual/linux/run_dual_pick_ci_once.sh \
  --pick-park --min-fps 28
```

宿主 cmdline 以 `axvisor.vm_start=1` 启动 Linux、以 `axvisor.vm_prepare=2` 在开机时
完成 Zephyr 的创建但不启动（直通 Linux 会接管宿主存储，延迟启动的 guest 必须先
完成镜像加载，之后的 `vm start` 不再需要宿主文件 I/O）。感知测试脚本放到后台并把
输出记入临时文件。当日志出现 `ROBOT_CONFIG_WAIT type=1` 时，发布端已经完成 ivshmem
发布及共享区初始化，board runner 才切回宿主用 `vm start 2` 启动已就绪的 Zephyr，
再返回 Linux 等待该脚本退出。就绪标记的轮询
预算为 300×0.1 秒；轮询期间进程提前退出或预算内未见标记都判失败，失败收尾仍会等待
测试脚本自行结束（其 BEGIN ACK 时限为 90 秒），更长时间由板级 `timeout` 兜底。
这建立明确的初始化依赖，避免 Zephyr 的非阻塞首次订阅在共享区尚未就绪时失败，随后
因直通 VM 的关闭映射被保留而无法再次取得订阅槽。启动顺序不代替配置交换和完整动作验收。
感知阶段不实时回放串口日志，防止串口反压耗尽控制器输入期限；结束后回放并保留原退出码。

感知端和控制端按以下顺序处理消息和失败：

1. **配置。** Linux 读取本板标定与控制参数，发送带 session、配置 CRC 的 `BEGIN`、
   `CHUNK` 和 `COMMIT`。Zephyr 逐条返回 `ACK`，校验并应用配置后返回 `APPLIED`。
   回复错误、拒绝或超时均失败；BEGIN 最多等 90 秒。配置完成后才开始性能计时。
2. **感知与动作。** Linux 每帧真实采集、解码、运行 NPU 和红桶检测，经 ivshmem 发送
   48 字节 `PerceptionResultV2`：序号、时间戳及球/桶的可见性、位置、大小、置信度。
   Zephyr 取最新有效结果决定底盘动作，以独立的 50 ms 周期推进机械臂；逐帧结果
   **没有 ACK**。前两个约 10 秒窗口各须达到 28 FPS。约第 20 秒起仍真实推理，
   但将感知结果切换到模拟到球，触发一次抓取。
3. Zephyr 在抓取后执行收臂，要求在 2.5 秒内取得连续三次容差内的关节反馈。三轮
   要通过正反转反馈，最后确认停车。短流程控制结果要求 `cycles=0 checks=126`。
4. 感知端查询 `CONTROL_FINISH`，继续发送感知数据直到收到同一会话的控制结果。
   控制端返回 `pending` 时继续等待，失败结果或超时使本次检查失败。
5. Linux 关闭摄像头、释放模型并关闭 ivshmem，输出
   `DUAL_PICK_APPLICATION_PASS`。脚本核对两个窗口、匹配的短流程控制结果、至少 25 秒时长、
   清理及零退出码；board 入口还须 `sync` 成功，才输出独占一行的
   `DUAL_PICK_CI_PASS guest=linux-zephyr`。中间日志和 Zephyr 串口文字不能代替最终结果。

NPU 调用错误、ivshmem 发送失败或丢帧、执行器读写/反馈错误都会失败；进入 CI 控制模式后，
未完成时约 350 ms 输入断流也会停车并锁定失败。少量坏帧允许剔除并记录，连续采集/解码
失败达到 10 次则退出，坏帧不计入有效 FPS。这项测试验证真实感知性能、双向通信和
受控执行器反馈；预设场景允许模拟夹持成功，不能证明识别准确率、真实抓球入桶、
地面行驶、长期稳定性或硬件急停。

本 SD 场景使用板卡类型 `OrangePi-5-Plus-Robot-UART6`，与 StarryOS + Zephyr 场景顺序
共用同一块板。感知程序、Zephyr 镜像和 CI 脚本须配套更新。感知程序的运行目录
`/home/orangepi/robot-ci/0.2.0/dual/linux` 独立于单客户机
`/home/orangepi/robot-ci/0.3.0/single` 与通用 `/home/orangepi/robot/aka-rk3588`。

Linux 感知程序需要以 root 权限读取 IVSHMEM 的 PCI capability。该板的 `orangepi`
账户仅供已有 Linux 客户机 root 权限的维护人员使用。用 `visudo` 在
`/etc/sudoers.d/robot-ci-020-dual-linux-direct` 配置下列固定命令及参数的免密授权。

```sudoers
orangepi ALL=(root) NOPASSWD: /home/orangepi/robot-ci/0.2.0/dual/linux/run_dual_pick_ci_once.sh --pick-park --min-fps 28
```

## 6. 如需迁移到 eMMC

当前仓库只提供 SD 配置。如需增加 eMMC，建议在 `dual-linux-zephyr/emmc/`
中放置三个 eMMC 专用文件，不要把第二个 `build-*.toml` 放到当前 SD
wrapper 中。

### 6.1 Linux VM 配置

复制 `guest.toml` 为 `emmc/linux-smp1-emmc.toml`。保留内存布局、镜像路径、
`disabled` 资源和 `robot-ivshmem` 不变，只修改 `[kernel].cmdline` 中的 Linux 客户机
根设备：

```toml
# SD
cmdline = "root=/dev/mmcblk1p2 ..."

# eMMC（历史板卡编号，仍需实机确认）
cmdline = "root=/dev/mmcblk0p2 ..."
```

### 6.2 AxVisor build 配置

复制当前 `build-aarch64-unknown-none-softfloat.toml` 为
`emmc/build-aarch64-unknown-none-softfloat.toml`。`features`、`log`、`target` 和 `[env]`
保持不变，只把 `vm_configs` 的 Linux 项指向 eMMC VM 配置：

```toml
vm_configs = [
  "test-suit/axvisor/board/orangepi-5-plus/robot/dual-linux-zephyr/emmc/linux-smp1-emmc.toml",
  "test-suit/axvisor/board/orangepi-5-plus/robot/common/guests/zephyr-dual/guest.toml",
]
```

### 6.3 board 配置

复制 `board-orangepi-5-plus-dualguest-robot.toml` 为
`emmc/board-orangepi-5-plus-dualguest-robot-emmc.toml`，并修改 `board_type` 为 eMMC
板卡在 ostool 中的独立类型，例如：

```toml
board_type = "OrangePi-5-Plus-DualGuest-robot-emmc"
```

SD board 配置的 `uboot_cmd` 第一项显式设置了 SD 宿主 bootargs。eMMC 版应将该项
删除，使用板卡已确认的 eMMC 默认 bootargs；如果板卡没有可用的默认值，则将
它改为实测的 eMMC 宿主根分区。后续 UART6 时钟、管脚寄存器、
`shell_prefix`、`shell_check_steps[].shell_cmd`、`success_regex`、`fail_regex` 和 `timeout` 均保持不变。

Linux VM 的 `[kernel].cmdline` 控制客户机根分区，board 配置中的 U-Boot
bootargs 控制 AxVisor 宿主根分区，两者需分别确认，不能互相代替。
