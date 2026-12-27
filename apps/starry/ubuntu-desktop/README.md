# Ubuntu Desktop 的 Wayland 启动

本配置用 StarryOS 内核直接启动已有的 Ubuntu Desktop 系统盘。`MemoryFs`、设备节点、文件打开上下文和网络接口的兼容性修复共同服务于原装 GNOME、终端和 Firefox；用户态程序使用发行版或 Mozilla 的原始二进制。

## 1. 运行条件

本入口使用 `cargo xtask starry qemu` 的显式系统盘模式。`ArgsQemu.rootfs` 跳过默认 Alpine 镜像准备，`RootfsWritePolicy::Discard` 让本次运行的写入在 QEMU 退出时丢弃。

### 1.1 宿主机

宿主需要 x86_64、可访问的 `/dev/kvm`、QEMU 的 GTK 显示支持，以及仓库固定的 Rust 工具链。`qemu-x86_64.toml` 明确选择 KVM、4 个虚拟处理器和 8 GiB 内存；KVM 不可用时启动应报错。命令窗口显示串口日志，另一个 QEMU 窗口显示虚拟机画面。

### 1.2 从零准备系统盘

已有 GPT 第二分区为 ext4 根分区的 Ubuntu Desktop raw 盘，可直接跳到第 2 节，使用原账号登录。其他分区布局要同步调整 `qemu-x86_64.toml` 的 `root=`。例如无分区的 ext4 镜像使用 `/dev/nvme0n1`。

准备脚本与镜像命令共用[发行版配置](../../../scripts/images/recipes.toml)，读取配置需要 Python 3.11+ 或安装了 `tomli` 的 Python 3.9+。在 Ubuntu 宿主机安装 `curl`、`openssl`、`p7zip-full`、`genisoimage` 或 `xorriso`、`qemu-utils`、`qemu-system-x86`、`qemu-system-gui` 和 `ovmf`。默认使用 `/usr/share/OVMF` 下的 `OVMF_CODE_4M.fd` 与 `OVMF_VARS_4M.fd`，其他位置可用 `OVMF_DIR` 指定。从仓库根目录运行：

```bash
apps/starry/ubuntu-desktop/prepare.sh install
```

脚本从 [Ubuntu 26.04 发布目录](https://releases.ubuntu.com/26.04/) 下载 `ubuntu-26.04.1-desktop-amd64.iso`（约 6.0 GiB）。本地已有 ISO 时跳过下载，两种情况都按固定的 SHA-256 校验。校验失败会停止并保留已有文件。只准备 ISO 可用 `prepare.sh iso`。已有同版 ISO 可直接指定：

```bash
UBUNTU_DESKTOP_ISO=/path/to/ubuntu-26.04.1-desktop-amd64.iso apps/starry/ubuntu-desktop/prepare.sh install
```

两条安装命令任选一条。安装器在无网络的 KVM 虚拟机里自动安装精简桌面，只能看到新建的 40 GiB 稀疏系统盘和两张只读光盘。安装完成后自动关机，脚本打印系统盘路径。默认目录是 `${XDG_CACHE_HOME:-$HOME/.cache}/tgoskits/ubuntu-desktop`。可先 `export UBUNTU_DESKTOP_DIR=/absolute/path` 指定其他目录，后续命令沿用该设置。已有 `vm` 目录时拒绝重装，另建测试盘请换目录。需要长期保留的盘请放在缓存目录以外。

**新盘登录和解锁使用同一账号。** 登录界面显示 Desktop Test，用户名为 `desktop`，默认密码为 `123456`。这个公开密码仅供隔离的临时演示环境使用，不要用于真实数据或可被他人访问的环境。要自定义密码，可在安装前用 `read -rs UBUNTU_DESKTOP_PASSWORD` 输入并执行 `export UBUNTU_DESKTOP_PASSWORD`，安装后执行 `unset UBUNTU_DESKTOP_PASSWORD`。这不会修改已有系统盘的密码。

制作 StarryOS Live 光盘时，安装[镜像构建依赖](../../../docs/docs/build/image.md)后可直接执行一条命令。首次构建会按需下载官方桌面 ISO 并提取内存根，无需运行安装器或虚拟机。只有版本、变体、架构和原盘摘要匹配的 Live 内存根才会自动复用。要从本节的演示盘导出，请显式指定 `--input raw:路径`。

```bash
# 也可使用 --arch aarch64 或 --arch riscv64 制作对应架构的光盘
cargo xtask images starry build --arch x86_64 --rootfs ubuntu
```

Ubuntu 26.04.1 Live ISO 已在 x86_64、AArch64 和 RISC-V 64 上完成 GDM 登录及 GNOME 终端验证。跨架构启动参数见[在 QEMU 中从光盘启动 Ubuntu 桌面](../../../docs/docs/build/image.md#35-在-qemu-中从光盘启动-ubuntu-桌面)，启动耗时和已知限制见[验证记录](../../../docs/docs/build/image.md#3-starryos-live-iso)。

### 1.3 用 Ubuntu 自带内核完成首次登录

```bash
apps/starry/ubuntu-desktop/prepare.sh linux
```

该命令直接启动新盘的 Ubuntu 引导器，修改会写回系统盘。首次登录后确认 `lsblk -f` 中 `nvme0n1p2` 挂载到 `/`。如需复测 Firefox，从 [Mozilla](https://www.mozilla.org/firefox/all/) 下载 Linux x86_64 发行包，在客户机解压到用户主目录，运行 `~/firefox/firefox --version` 确认。脚本不预装 Mozilla 解压版。在线媒体还需检查 DNS 和媒体依赖。通过桌面菜单正常关机，待 QEMU 退出后再切换内核。

## 2. 启动与验收

`build-x86_64-unknown-none.toml` 开启 UEFI、NVMe、VirtIO 网络、图形和输入。启动工具会追加一个含 StarryOS 的 EFI 系统分区，QEMU 将它连接为 `ide0-hd0`。`ide-hd.bootindex=0` 让固件优先加载该分区，随后由 StarryOS 挂载 NVMe 上的 Ubuntu 根分区。显式传入 `--rootfs-write-policy discard`，避免交互测试更改保留到原始系统盘。

VirtIO GPU 驱动默认探测独立的光标队列，GNOME 使用 Mutter 的默认光标策略。验收时在登录界面和桌面移动指针，检查位置、形状和点击目标是否一致。需要确认硬件光标是否生效时，可在 QEMU 配置副本的 `args` 中加入 `"-trace", "enable=virtio_gpu_update_cursor"`，观察移动时是否出现对应坐标的光标队列事件。仅凭屏幕上能看到指针无法区分硬件和软件光标。

### 2.1 切换到 StarryOS 内核

从仓库根目录运行以下命令。使用自备盘时将第二行改成实际系统盘的绝对路径。默认配置用 GTK 展示画面，串口日志留在命令窗口。

```bash
dir=${UBUNTU_DESKTOP_DIR:-"${XDG_CACHE_HOME:-$HOME/.cache}/tgoskits/ubuntu-desktop"}
UBUNTU_DESKTOP_DISK="$dir/vm/rootfs.raw"
cargo xtask starry qemu --arch x86_64 \
  --config apps/starry/ubuntu-desktop/build-x86_64-unknown-none.toml \
  --qemu-config apps/starry/ubuntu-desktop/qemu-x86_64.toml \
  --rootfs "$UBUNTU_DESKTOP_DISK" \
  --rootfs-write-policy discard
```

切换发生在虚拟机启动时，Ubuntu 盘上的 Linux 内核和 GRUB 保持原样。修改 StarryOS 源码后退出 QEMU，重新执行上面的命令，xtask 会按当前工作树构建并启动内核。要换回 Ubuntu 内核，退出 QEMU 后再次运行第 1.3 节的 `linux` 命令。自备盘则使用原来的虚拟机启动。不要让两个虚拟机同时使用同一个盘。

本应用需要外部磁盘、KVM 和人工交互，已从 `starry app qemu --all` 排除。宿主没有图形会话时，可以在该配置的副本中选择 QEMU VNC 显示，保留其余客户机参数和根盘写入策略。录制应同时包含启动命令、串口日志和虚拟机画面。

### 2.2 实际客户机操作

通过 GDM 正常登录，确认 `loginctl` 的图形会话类型是 `wayland`；首次欢迎页可以正常关闭，再打开终端执行 `echo OK`，同时检查输出和新的命令提示符。Firefox 使用 Mozilla 官方原始发行文件，按其解压位置设置 `FIREFOX_DIR="$HOME/firefox"`，通过 `MOZ_ENABLE_WAYLAND=1 "$FIREFOX_DIR/firefox"` 启动。

播放带时间码的本地静音 WebM 测试视频，观察图案与时间码是否同步变化。可用 QEMU 用户网络从客户机访问宿主回环 HTTP 服务，例如 `http://10.0.2.2:18736/`。首次启动需先完成欢迎页，确认播放器可见后再采样。Bilibili 等在线站点需单独验证。播放证据记录 `requestVideoFrameCallback`、媒体时间和 `getVideoPlaybackQuality()` 的原始值；`totalVideoFrames` 包含丢弃帧，不能当作成功解码或显示的帧数。等待以页面、画面、服务状态或进程退出为条件；测试预算是故障截止时间，不作为固定启动延时。

### 2.3 锁屏与恢复

在终端保留一个可辨认的窗口，使用 Super+L 锁屏，再按键唤醒。确认出现密码提示，使用测试账号解锁。在原终端再次执行 `echo UNLOCKED`，检查输出和提示符。分别保存登录后的会话类型、终端输出、锁屏、恢复后的窗口和播放中的连续画面。不要记录密码或把个人信息提交到仓库。

## 3. 验收边界

本应用把已有的 GNOME、Wayland 和浏览器放在同一个会话中运行，验证跨进程的输入、显示和会话恢复。设备级用例单独通过仍需进行上述交互。系统盘、浏览器版本、媒体来源和运行结果随 PR 记录。Mozilla 解压版与 Snap、静音播放与音频输出、软件渲染与硬件加速分别验收。
