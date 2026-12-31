# SE3588 上的 Ubuntu Xfce 图形实验

在 StarryOS 内核上运行 SE3588 厂商 SDK 的 Ubuntu 22.04 ARM64 图形程序。Xorg 和系统总线由启动脚本管理。默认自动登录实验账号 starry，启动程序清空补充组，切换到 UID 和 GID 1000，再启动 D-Bus 用户会话和 xfce4-session。根目录来自内存盘，未运行 Linux、systemd、PAM 或 LightDM。此实验只适用于独占的测试设备。

## 1. 启动桌面

需要厂商 SDK 中已经展开的 `ubuntu22.04/binary` 目录，以及 [显示实验](../../../../platforms/axplat-dyn/boards/se3588/boot/display/README.md)使用的构建工具。将 Linkr 接到 HDMI0 和 USB，保持供电。默认由 StarryOS 配置 HDMI0，无需编译 U-Boot 辅助程序。设置 `SDK` 为厂商 SDK 根目录，后续命令在仓库根目录运行。

### 1.1 基础镜像

不指定 `SE3588_MESA_ROOT` 时，Xorg 使用软件绘制。此配置仍会测试 Mali 的固定显示着色器。需要 Xorg 使用 Mali 加速时，改用下一节的构建命令。

```sh
dir=platforms/axplat-dyn/boards/se3588/boot/display
bash "$dir/build.sh" --ubuntu "$SDK/ubuntu22.04/binary"
```

### 1.2 Mali 加速镜像

`build-mesa.sh` 在宿主机生成着色器编译工具，再以 SDK 为根目录交叉编译 Mesa 25.2.7 的 Panfrost、GBM 和 EGL。准备解压的 [Mesa 源码](https://archive.mesa3d.org/mesa-25.2.7.tar.xz)并将 `MESA_SRC` 指向源码目录。实测压缩包 SHA-256 为 `b40232a642011820211aab5a9cdf754e106b0bce15044bc4496b0ac9615892ad`。构建工具包括 Meson 1.8.5、Ninja、Python 3 与 Mako、Bison、Flex、AArch64 GCC/G++ 13、LLVM 与 Clang 18、libclc、LLVM SPIR-V Translator 18 和 SPIRV-Tools。宿主机需要能构建 Mesa 的开发包，SDK 需要包含 GCC 11 的 C++ 头文件、libdrm、zlib 和 Xorg 的 `libglamoregl.so`。

`GLVND_PREFIX` 默认为 `/usr`。另行解包 libglvnd-dev 时传入包含 `include/glvnd` 和 `lib/*/pkgconfig/libglvnd.pc` 的目录。脚本仅借用该包的厂商接口头文件和版本信息，运行时的 GLVND、Xorg 与 libc 仍来自 SDK。`out` 必须是尚未创建的目录。

```sh
dir=platforms/axplat-dyn/boards/se3588/boot/display
app=apps/starry/ubuntu-desktop/se3588
out=$(mktemp -d)/mesa
bash "$app/build-mesa.sh" "$SDK/ubuntu22.04/binary" "$MESA_SRC" "$out" "${GLVND_PREFIX:-/usr}"
SE3588_MESA_ROOT="$out/prefix" bash "$dir/build.sh" --ubuntu "$SDK/ubuntu22.04/binary"
```

`prepare.py` 在这份镜像中启用 `AccelMethod=glamor`。`desktop.sh` 先核对两个 EGL 上下文切换前后的真实渲染结果，再启动 Xorg。只有 Xorg 使用 GLSL 1.30 兼容设置、CPU 4 至 7 和 16 毫秒的调度间隔。没有检测到 Mali 加速时启动失败。当前仅允许具备 `CAP_SYS_ADMIN` 的受信任进程提交 Panthor 命令，普通桌面用户经 Xorg 绘制。GLX 关闭，未启用 Vulkan。接口范围见[兼容性记录](compatibility.md)。

### 1.3 会话控制

默认直接进入桌面并保持运行。限时板测可在构建命令前加 `SE3588_DESKTOP_SECONDS=185`，允许设置 1 至 86400 秒。终端和文件管理器通过 XDG 自动启动。终端内的 `exit` 只结束当前 Shell。正常结束桌面应从 Xfce 菜单注销，或执行 `xfce4-session-logout --logout`。会话管理器退出后，PID 1 请求重启。登录页按 Esc 可结束实验。请先保存文档再注销。

独占实验台可在自动登录时设置 `SE3588_SERIAL_LOGOUT=1`。出现 `GUI serial logout ready` 后，在原有串口会话单独输入一行 `xfce-logout` 即可请求正常注销。该入口默认关闭，只接受这一条命令。

保留构建输出目录中的各组件。按照显示实验进入 U-Boot，将本次 FIT 加载到 `0x3800000`。通过会话 TFTP 下载时使用本会话返回的服务器地址和文件路径，不保存环境变量。设置 `fit` 和 `port` 分别指向 FIT 和独占的本地串口。

```sh
python3 "$dir/boot.py" "$port" "$fit" --boot --ubuntu
```

加速镜像在上述命令末尾追加 `--glamor`，检查两条应用队列、GLES 上下文切换、Xorg 的 Mali 渲染器和 GBM 直接读取。ostool 会话内复用已有串口，通过 `prepare(run, package, linkr=True, ubuntu_ramdisk=fit.parent / "ram.cpio", native_hdmi=True)` 生成启动命令。不要并行连接本地串口。需要对照固件路径时，命令行另加 `--hdmi "$helper"`，并确保辅助程序与板载固件完全匹配。

## 2. 用户登录与存储

默认镜像将账号和家目录存入内存，并允许控制台用户直接访问桌面，包括持久化模式下已有的个人文件。需要手动登录时，在构建命令前加 `SE3588_AUTOLOGIN=0`。此时使用 libsodium 校验密码。首次在 Linkr 设置 8 至 64 位可打印 ASCII 测试密码，按 Enter 后重复输入确认，再用它登录。不要使用真实密码。密码校验记录保存在 `/home/.login`，不会写入构建镜像。启动工具通过独占串口为每次启动设置新的设备树随机种子。不要记录含种子的 U-Boot 命令和回显。

持久化模式需预先在板载 Ubuntu 分区根目录准备 `/.starry-home-v1.img`。确认设备是 SE3588，分区为 `/dev/mmcblk0p6`，在 Linux 下离线检查通过、已备份重要数据后再准备文件。已有文件不得覆盖。只对新建的普通文件创建文件系统，禁止对分区执行格式化。

从本目录在板载 Ubuntu 运行 `sudo sh prepare-home.sh <已检查的挂载点>`，仅首次准备时运行。脚本需要支持上述 ext4 功能的 e2fsprogs。

```sh
SE3588_PERSISTENT=1 SE3588_DESKTOP_SECONDS=0 bash "$dir/build.sh" --ubuntu "$SDK/ubuntu22.04/binary"
```

该配置启用 eMMC 和 ext4，将外层分区挂载到仅管理员可访问的目录，再通过 loop0 挂载 64 MiB、卷标为 STARRY_HOME 的独立 ext4 文件到 `/home`。首次启动从 `/etc/skel` 复制桌面配置。分区标有错误、需要日志回放或文件检查失败时停止启动，不能将失败当作空白账号。此文件没有加密，板载 Linux 管理员可以访问。桌面仅使用测试数据。

## 3. 桌面验收

检查 Xorg 分辨率、XInput 键鼠、窗口管理器属性和 D-Bus 服务。厂商的 xfce4-session.xml 按顺序启动 xfwm4、xfsettingsd、xfce4-panel、Thunar 和 xfdesktop。面板使用实验配置，打包前检查 XML 语法。还要在 Linkr 上打开应用菜单和设置，在 Thunar 中进入 Documents，拖动窗口并在终端执行 `echo hello`。仅有窗口树不能证明 HDMI 已出图。

SE3588-1 上的 Xorg 使用 `modesetting` 驱动打开 `/dev/dri/card0`。StarryOS 初始化 HDMI0 后检查 SYS_GRF 的热插拔检测电平、VOP2 的 VP0 时序、平面地址及步长。识别成功时 DRM 注册 HDMI-A 接口，Xorg 报告 `HDMI-1`。原生路径初始化失败会拒绝接管该显示层。日志中的 `Virtual-1` 不证明 HDMI 已连接。实测 Ubuntu 22.04.5 的 Xorg 使用 1920×1080 模式，XInput 注册 Linkr 键盘和两种鼠标，窗口树包含 1920×41 的面板、1920×1080 的 xfdesktop、640×480 的 Thunar 和 Xfce 终端。此前使用 `fbdev` 时窗口树也存在，但 Linkr 端黑屏。排查时应区分窗口创建、实际显示和键鼠交互三个环节。

### 3.1 桌面图标

在 Xfce 终端执行 `xfconf-query -c xsettings -p /Net/IconThemeName`，应输出 `elementary-xfce-dark`。深色面板主题继承 `elementary-xfce`，两者都来自 SDK。只带部分 Adwaita 图标会让菜单、面板按钮和桌面文件夹显示相同的灰色占位图。构建时保留主题内部别名，将发行版标志解析为镜像内的相对链接，并为设置菜单补齐 `preferences-desktop-personal` 的 hicolor 回退图标。

在 Linkr 核对左上角的蓝色应用菜单、显示桌面按钮、File System 的硬盘和 Home 的文件夹。SE3588-1 实测这四处图案不同，GTK 能解码主目录、硬盘、文件管理器、终端和注销等 42 个图标。桌面截图验证 X11 像素，接收端仍需单独确认。

在 SE3588-1 上连续四次观察到系统总线应答，以及面板、设置、通知和缩略图服务的会话总线名称。可以在 Xfce 终端中复查应用入口。

```sh
gio launch /usr/share/applications/xfce-settings-manager.desktop
xwininfo -root -tree | grep xfce4-settings-manager
```

实测出现 650×542 的 Settings 窗口。10×10 的辅助窗口不能作为成功依据。系统仍报告 GLib 参数断言和缺少电源管理探测工具 `pm-is-supported`，未验证休眠和唤醒。Linkr 已确认可以打开窗口。

### 3.2 窗口移动

默认使用 8 个 CPU、xfwm4 合成和双缓冲。关闭窗口阴影和 xfwm4 额外的垂直同步等待，由 KMS 控制提交节奏。串口应报告 `Xfce compositor active`、`Xfce icons loaded: 42` 和 `buffers=2`。连续拖动终端经过文件管理器，观察被遮挡区域是否及时恢复。停止拖动后检查旧窗口边框、菜单和指针是否残留。采集器编码与浏览器播放需要在 Linkr 单独观察。

早期用窗口管理命令直接移动窗口，未模拟按住鼠标。SE3588-1 在 1920×1080 下测试过两轮水平移动。每轮对 920×600 的窗口请求 90 次位置更新，间隔至少 16.67 ms。原配置每秒完成约 25 次，开启合成后约 51 至 52 次，增加交替扫描缓冲后两轮均约 52 次。最后两轮位置更新耗时的第 95 百分位分别为 29.21 和 28.94 ms。抽样回读 X11 合成图像的中线没有发现旧位置残留。此值仅反映指定工作负载下的窗口更新，无法衡量 HDMI 逐帧输出或远程端到端延迟。普通镜像不运行移动测试，也不抓取用户画面。

原生 HDMI0 的 VOP2 使用 Esmart0 显示桌面，Cluster0 单独显示 64×64 的 ARGB8888 指针。`VOP2 cursor visible` 说明图层已提交。移动时只修改位置和取图偏移，形状变化才更新指针图像。出现 `VOP2 cursor unavailable` 时需单独排查图层供电和占用。

需要可重复的拖动检查时，给加速镜像构建命令追加环境变量 `SE3588_DRAG_CHECK=1 SE3588_DESKTOP_SECONDS=185`，启动时在 `--ubuntu --glamor` 后加 `--check-drag`。只在独占、自动登录、非持久化的内存桌面运行，等到 `DRAG passed` 再操作鼠标。`check-drag.c` 用 XTEST 按住 920×600 窗口的标题栏，第一轮按 60 Hz 发送 120 次移动，单独记录从松开到 XSync 返回的耗时。第二轮逐次读取合成图像中穿过窗口的横线，检查连续性、宽度和最终位置。测试销毁自己的窗口并恢复指针。该选项默认关闭。

SE3588-1 的同一组拖动对照中，修正 GPU 映射共享属性前有 38/42 次截面不完整，修正后 692 次抽样均连续。再启用独立指针后，松开到 XSync 返回由 2.17 至 3.58 秒降至毫秒级。最后一轮实测为 12.436 毫秒，抽查 120 次没有断块。另两轮分别为 6.590 毫秒和 23.332 毫秒。此处的计时和抽查均在 X11 内进行，不能据此推断 Linkr 帧率。

### 3.3 文件关联与保存

在 Thunar 进入 Documents，双击 Notes.txt。也可以在终端执行以下命令。

```sh
gio mime text/plain
gio open /home/starry/Documents/Notes.txt
```

默认程序应为 `org.gnome.gedit.desktop`。在 Gedit 新增一行 `hello` 后按 Ctrl+S，关闭编辑器，从 Thunar 再次打开文件，检查新增内容。SE3588-1 上已通过 Linkr 确认这组操作。测试只覆盖同一会话中的本地文件读写。GIO 使用本地文件后端，编辑器可能报告无法保存编码或光标位置等附加信息。

跨重启验证使用同一份持久化镜像。首次自动登录后在 Documents 新建文件，保存并注销。确认串口出现 `Home: eMMC unmounted`，再次启动该镜像，在普通用户会话中核对文件内容。SE3588-1 已按此顺序以 UID 1000 写入和读回测试内容。不要在写入期间断电。分区或镜像非正常卸载时先在未挂载状态下做离线检查。

在板载 Ubuntu 的 X11 桌面上可以另行执行 `sh check-gpu.sh`。此对照需要 xrandr、timeout 与 glmark2-es2，分别检查 HDMI 模式、Mali-G610 渲染器和三个实际渲染场景。对照结果仅适用于运行该脚本的系统。

## 4. 与板载桌面的差异

内存盘仅包含选定的 Ubuntu 程序、图标、主题和工具。系统总线与会话总线独立运行。没有接入板载账号、电源管理和完整的系统服务。HDMI0 在启动时固定为 1920×1080、60 Hz，暂不支持运行时热插拔或更改显示模式。

## 5. 网络加载

厂商 U-Boot 2017.09 的网络下载示例如下。预先确认 TFTP 服务提供的是本次构建的可信镜像，将尖括号替换为实际值。该固件的 `tftpboot` 会匹配 `tftpbootm` 并立即尝试引导，使用完整的 `tftp` 命令才会在下载后保留提示符。

```text
setenv autoload no
setenv netretry no
dhcp
setenv serverip <server-ip>
tftp 3800000 <image-path>
```

## 6. Mali-G610 启动检查

此实验的 `se3588-mali` 功能在启动用户程序前独占空闲 GPU，使用固件配置的电压与频率。先核对板型、供电节点和 GPU 地址，再打开 RK3588 的四个 GPU 时钟门，启用电源域 12 并检查总线空闲状态。驱动映射控制寄存器、MMU 和内核门铃 0。仅在没有运行中的 MCU 或已启用的 GPU 中断时，才允许发送一次 CSF 软复位命令。

在同一次桌面启动中检查串口。先核对 `Mali-G610 id=` 和四个着色器核心，再检查 `SE3588 Mali-G610 soft reset IRQ OK`。后者要求 GPU 中断处理函数收到复位完成事件，写一清除后读回确认，最后屏蔽中断源并释放处理函数。探测失败时仍可启动软件桌面，因此不能用窗口创建判断 GPU 是否正常。检查期间保持供电和时钟。

SE3588-1 实测 GPU ID 为 `0xa8670005`，核心位图为 `0x50005`，地址空间位图为 `0xff`，CSF ID 为 `0x040a0412`。设备树中的 GPU 中断为 SPI 94，解析后的硬件中断号为 126。启动脚本的 `--ubuntu` 检查同时要求 GPU 标识、复位中断成功和桌面启动标记。

### 6.1 CSF 固件通信

构建脚本在内存盘开头预留 268 KiB 的空文件，后面拼接压缩的桌面文件。网络下载的镜像不含 GPU 固件。启动时 U-Boot 从板载 `mmc 0:6` 只读加载 `/usr/lib/firmware/mali_csffw.bin` 到 RAM 中的预留位置，不改动 eMMC。启动脚本校验长度与 CRC32，驱动再按 SHA-256 确认固件版本。缺失或版本不符时应停止测试，不能用其他固件填充。

平台仅为 RK3588 根总线上的 GPU 提供专属 DMA 地址，使用低 4 GiB 的物理内存并显式维护缓存。固件通过 GPU 的 AS0 四级页表访问其代码、数据和共享区域。此路径跳过需要安全分配器的保护区域，未启用保护模式。验证程序启动 L2 与 MCU，检查全局接口中断和能力表，翻转 PING 请求位并写入门铃 0，等待固件更新应答位。成功后保留固件和页表供显示使用。若无法确认 GPU 已停止访问，保留相关分配直到重启。


SE3588-1 已验证固件接口版本 `0x01010000` 和 8 个命令流组。固件自身映射 176 页，队列测试另需用户输入输出页与挂起缓冲区。CSF 的 MMU 原始状态仅低 16 位表示各地址空间的页错误，GPU 故障通过单独的 GPU 状态寄存器报告。

### 6.2 命令执行与桌面交互

固件启动后，内核为命令流组 0 建立独立的 AS1 页表。内核提交 64 组 MOVE、MOVE32 和 SYNC_SET，要求队列取走 1536 字节，逐一核对 64 个按 64 字节对齐的目标字及每个槽位其余的零值保护字，最后一个目标值应为 `0x06103588`。另检查 24 批着色器计算、全屏及局部 XRGB 写入。命令流组 1 的 AS2 独立验证间接调用。

桌面提交走 Mali-G610 固定着色器和 VOP2 主显示层。核对 `Mali-G610 VOP2 primary active` 和递增的 `Mali display frames=`，行数小于 1080 表示局部更新。开启 Mesa 时，命令组 1、2 分别使用 AS2、AS3。检查 `Mali-G610 GLES context switch OK`、`glamor X acceleration enabled on Mali-G610 (Panfrost)` 和 `Mali GBM direct read 1920x1080`。前者证明独立的 EGL 绘制和读回，后两者验证 Xorg 启用了加速并且显示提交能直接读取 GBM 缓冲区。

SE3588-1 已实测上述应答、命令执行和 1920×1080 的 Xfce 窗口创建。Linkr 在固件通信测试中已确认可见面板、拖动和终端输入。每次调试仍需分别检查图形输出和 GPU 结果。

早期 xterm 演示中，两次连续启动均收到 `0x06103588`。第二次通过 Linkr 在终端执行 `exit`，串口记录 xterm 和 xfwm4 以状态 0 退出，桌面会话约 68 秒后结束，早于 145 秒的自动重启时间。随后板载 Ubuntu 恢复登录提示。
