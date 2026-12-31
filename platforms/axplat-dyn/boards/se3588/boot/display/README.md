# SE3588 的 StarryOS 开机显示实验

默认路径复用厂商 U-Boot 已点亮的 MIPI1 面板，适用于 VP3 驱动 Esmart3 的 1200×1920 模式。只接管固定显示层，面板供电、时钟和初始化仍由固件负责。HDMI0 另有下述单次启动路径。两条路径都不支持热插拔、旋转和触摸。请在能从现场复位的开发板上验证。

## 构建

在仓库根目录运行以下命令。需要 AArch64 Linux 静态交叉编译工具链、cpio、fdtput、mkimage 及 Python 3 的 pyserial。

```sh
dir=platforms/axplat-dyn/boards/se3588/boot/display
bash "$dir/build.sh"
```

保留输出目录中的四个文件 `screen.itb`、`starry.bin`、`ram.cpio` 和 `se.dtb`。脚本用独立构建配置启用启动画面和图形接口，未启用 RK3588 eMMC 驱动。内存盘只有一个显示探针，不挂载 Ubuntu 根分区，测试后会请求软件重启。

## 单次启动

使用网络加载时，参照 [Ubuntu Xfce 实验的 TFTP 步骤](../../../../../../apps/starry/ubuntu-desktop/se3588/README.md#5-网络加载)，无需在板载系统盘放置文件。发现文件系统报错时应避免向该分区写入。

在厂商 U-Boot 2017.09 停止自动启动，将本次生成的 `screen.itb` 加载到 RAM 的 `0x3800000`。例如，若 Ubuntu 用户已将临时文件放到下述位置，可在 U-Boot 只读加载。

```text
mmc dev 0
mmc rescan
ext4load mmc 0:6 3800000 /home/liyismart/se-screen-test.itb
```

确认读取字节数与本机文件大小一致，退出其他串口客户端，保留 U-Boot 提示符。在本机将 `fit` 设为构建输出的完整路径，并核对串口。先运行检查，通过后才使用第二条命令启动。

```sh
python3 "$dir/boot.py" /dev/ttyUSB17 "$fit"
python3 "$dir/boot.py" /dev/ttyUSB17 "$fit" --boot
```

脚本核对板型、内存范围、DSI 时序和原有 Logo 图层。启动时核对 FIT 的 CRC32，从已加载的包中复制并比对内核和内存盘，修改设备树副本。CRC32 只用于检测传输差错，请只使用可信来源的镜像。保留原有显示时序，将 Esmart3 切到全屏 XRGB8888，行距为 4800 字节。临时设备树的 `/chosen/framebuffer@30000000` 通过 `simple-framebuffer` 向 someboot 交接同一片内存。该区域由 someboot 从空闲 RAM 中保留，不能与其它固件资源或下载区重叠。脚本不执行 saveenv。

验收时检查串口出现 `SE3588 FB READBACK OK`，同时观察 DSI 屏上部的八条彩条和底部灰阶，约 120 秒后重启。读回只验证 /dev/fb0 软件缓冲区。若串口只有寄存器回读、未进入用户态，或屏幕没有对应画面，均不能认定显示验证完成。失败时保留串口日志并先恢复正常启动，回到 Ubuntu 后清理本次暂存的镜像。

## HDMI0 和 Linkr 的单次启动

Linkr 采集 HDMI0，无法显示 VP3 的 DSI 画面。按上文停在厂商 U-Boot，并加载 FIT。保持 HDMI0 接收端通电并连接，在独占的串口运行下列命令。Ubuntu 桌面实验使用 `--ubuntu` 时默认选择这条路径。

```sh
python3 "$dir/boot.py" /dev/ttyUSB17 "$fit" --native-hdmi --boot
```

原生路径要求 HDMI0 尚未启动。启动工具只核对原有路由、初始化帧缓冲内存和设置临时设备树中的 `starry,hdmi0-native`，不在 U-Boot 里探测未上电的 HDMI 寄存器。StarryOS 核对设备树，开启电源域和时钟，配置引脚、读取 EDID，再配置 HDPTX、DW-HDMI-QP 和 VOP2 的 VP0/Esmart0。只支持接收端声明的 1920×1080、60 Hz 模式。

在串口核对 `SE3588 native HDMI0 EDID 1080p60 frames=2` 和 `SE3588 HDMI0 HPD=true VOP2 VP0 scanout=true`。接收端支持状态读取时应报告 `Locked`。若报告 `Unreported`，需要从接收端画面确认是否出图。显式失锁或读取失败会终止检查。SE3588-1 上的 Linkr 报告 `Unreported`，实测可显示 StarryOS 启动的 Xfce。彩条实验另需核对 `SE3588 FB READBACK OK` 和实际彩条。

原生 HDMI0 的 Xfce 桌面另外使用 Cluster0 作为硬件指针。`boot.py --ubuntu` 需观察指针就绪和首次显示。按[加速桌面说明](../../../../../../apps/starry/ubuntu-desktop/se3588/README.md#12-mali-加速镜像)打包 Mesa 后，在启动命令中追加 `--glamor`。只有启用了拖动检查的独占内存镜像才使用 `--check-drag`。该选项同时检查指针移动次数和窗口图像连续性。

### 使用厂商辅助程序作为对照

厂商 U-Boot 2017.09 的
`rockchip_hdptx_phy_hdmi_bind` 要求 HDMI PHY 下存在 `clk-port` 子节点。
本板设备树却让 HDMI0 的 `link_clk` 直接引用 PHY。此时串口会先出现
`no subnode for hdmiphy@fed60000`，随后出现 `can't get link_clk`。

真板验证使用 SE3588-1 和 Linkr 1080P60。保持 HDMI0 接通，按上文准备镜像并停在 U-Boot。将 `sdk` 指向与板载固件完全匹配、带有原始 ELF 和生成头文件的厂商 U-Boot 构建目录。下面的启动命令替代 DSI 启动命令，每次冷启动只选一路。

```sh
bash "$dir/build-hdmi.sh" "$sdk"
# 将 helper 设为上一步输出的 hdmi.bin 绝对路径
python3 "$dir/boot.py" /dev/ttyUSB17 "$fit" --hdmi "$helper" --boot
```

只在独占串口时运行。使用 ostool 时由同一租约收发命令，可复用
`boot.prepare(run, boot.payloads(fit), helper)`。两个路径参数使用 Python
`Path`，`run` 等待提示符、检查错误并返回串口文本。最后将返回的
`booti` 命令发给板卡。不要同时直连串口。

辅助程序使用厂商内部函数，仅适配 2017.09 的 2026-11-26 08:53:08 版本。
构建脚本检查 ELF，启动前还会检查运行地址与代码段 CRC32。只使用自己构建的可信程序。
程序在 RAM 的 `0x0c000000` 运行，补齐运行中设备树的时钟节点，重新探测 HDMI0，
借用厂商驱动初始化 VP0/Esmart0。脚本检查时钟锁定、1080p60 时序、图层地址和行距，
再将 1920×1080、每行 7680 字节的缓冲区交给 StarryOS。若中途失败，先正常重启再试。
该方法不修改板载固件，不提供 StarryOS 原生 HDMI 模式设置或双屏桌面。

验收时同时核对串口的 `HDMI 1920x1080 enabled=1`、`SE3588 FB READBACK OK`
和 Linkr 中的彩条及灰阶。启动图可能很快被彩条覆盖，彩条保留约两分钟后系统重启。

### 设备树离线检查

`uboot-hdmi0.dtso` 是针对仓库随附 SE3588 时钟表的实验性覆盖。下面的命令仅生成
本地检查用的设备树副本。必须在厂商 U-Boot 绑定显示驱动之前应用到其控制设备树。
在 U-Boot 命令行修改即将交给 StarryOS 的设备树已经太迟。不要覆盖 Linux 使用的原始设备树。

```sh
out=$(mktemp -d)
dtc -@ -I dts -O dtb -o "$out/hdmi.dtbo" "$dir/uboot-hdmi0.dtso"
fdtoverlay -i "$dir/../se3588.dtb" -o "$out/control.dtb" "$out/hdmi.dtbo"
fdtget -t x "$out/control.dtb" /hdmi@fde80000 clocks
fdtget -t x "$out/control.dtb" /hdmiphy@fed60000/clk-port phandle
```

最后一个时钟引用应等于子节点的 phandle，前十个时钟和 HDMI0 的
`phys` 保持不变。探针也可检查 1920×1080 的 XRGB8888 缓冲区。
该离线覆盖未直接上板。StarryOS 原生 HDMI0 路径无需此覆盖。

## Linkr 键鼠与 Weston

此路径使用 SE3588 的第二个 EHCI 控制器和启动时已经接入的 Linkr。保持 HDMI0、USB 数据线和 Linkr 供电连接。仅支持本次实测的三接口 USB 配置，包含键盘、绝对坐标鼠标和相对坐标鼠标。不要仅凭通用 Linux Gadget 的厂商和产品编号识别设备。运行时插入或断开后重新接入需要重新启动。

准备一个包含 AArch64 Weston、DRM 后端、Pixman、libinput、XKB 数据及应用的精简桌面内存盘。在没有 udev 服务的内存盘中，将本目录的 `seed-input.sh` 放入根目录，在启动 Weston 前执行。脚本需要 `mkdir`、`cat` 和 `sed`，从每个事件节点的 sysfs 属性生成对应的 udev 数据。内存盘须有可执行的 `/init`，负责设置运行目录、启动桌面、测试后正常重启。不要将包含账号凭据的根文件系统打包。

```sh
bash "$dir/build.sh" --linkr /path/to/desktop.cpio.gz
```

按前文加载新镜像，向 `boot.py` 追加 `--linkr`，或调用 `prepare(run, package, hdmi, linkr=True)`。该选项在固件中核对 USB 供电开关和复位线，临时启用 USB PHY 与供电，然后再交接显示。默认彩条探针不包含桌面。

分别核对以下结果。

1. 内核识别集线器与 Linkr，出现三个 `/dev/input/event*` 节点。
2. Weston 日志中 libinput 配置了 `Linkr Keyboard`、`Linkr Absolute Mouse` 和 `Linkr Relative Mouse`，`wayland-info` 列出 `wl_seat`。
3. 通过 Linkr 移动指针并点击编辑器，输入测试文本并按退格。核对实际指针位置、窗口焦点和编辑结果。仅枚举设备无法证明输入已经送达。

### 真板验证记录

SE3588-1 经 HDMI0 输出 1920×1080，使用 Linkr 网页控制 Weston 桌面。测试使用真实 USB 输入，未启用模拟报告或 Weston 的 `--continue-without-input` 选项。串口记录到以下结果。

| 检查项 | 观察结果 |
| --- | --- |
| 设备枚举 | EHCI 识别 `05e3:0610` 集线器和 `1d6b:0104` 复合设备 |
| 桌面 | libinput 配置三个输入设备，Wayland 发布 `wl_seat` |
| 键盘 | 接口 0 收到报告，对应事件节点产生 `EV_KEY`，编辑器可输入 |
| 绝对鼠标 | 接口 1 收到报告，对应事件节点产生 `EV_ABS` 和 `EV_KEY`，可移动指针、点击和拖动窗口 |

本次未验证真实相对鼠标报告、滚轮或热插拔。板卡切换系统时，等 Linkr 重新连接且桌面应用启动后再操作。保留板卡租约直到完成交互验证。
