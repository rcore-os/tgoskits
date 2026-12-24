# Ubuntu Desktop 的 Wayland 启动

本配置用 StarryOS 内核直接启动已有的 Ubuntu Desktop 系统盘。`MemoryFs`、设备节点、文件打开上下文和网络接口的兼容性修复共同服务于原装 GNOME、终端和 Firefox；用户态程序使用发行版或 Mozilla 的原始二进制。

## 1. 运行条件

本入口使用 `cargo xtask starry qemu` 的显式系统盘模式。`ArgsQemu.rootfs` 跳过默认 Alpine 镜像准备，`RootfsWritePolicy::Discard` 让本次运行的写入在 QEMU 退出时丢弃。

### 1.1 宿主机

宿主需要 x86_64、可访问的 `/dev/kvm`、QEMU 的 GTK 显示支持，以及仓库固定的 Rust 工具链。`qemu-x86_64.toml` 明确选择 KVM、4 个虚拟处理器和 8 GiB 内存；KVM 不可用时启动应报错。命令窗口显示串口日志，另一个 QEMU 窗口显示虚拟机画面。

### 1.2 发行版系统盘

使用已完成用户和桌面配置的 Ubuntu ext4 系统盘。当前验收资产是 Ubuntu 24.04.5 LTS、GPT 第二分区为 ext4，预装桌面和媒体依赖并配置了 DNS。启动配置通过 `RootSelector` 的 `/dev/nvme0n1p2` 选择该分区；使用其他分区布局时，应按实际布局修改 `cmdline` 的 `root=`。原始、无分区的 ext4 镜像对应 `/dev/nvme0n1`。

已有符合上述布局的系统盘可直接进入第 2 节。从零安装时可以使用以下流程，安装和更新操作都在准备阶段完成。

1. 从 [Ubuntu 24.04 发布目录](https://releases.ubuntu.com/24.04/) 下载 Desktop amd64 ISO，按同目录的 SHA256SUMS 校验。为安装虚拟机创建一个新的空白 raw 盘，例如在不存在同名文件的目录运行 `qemu-img create -f raw ubuntu-desktop.raw 40G`。40 GiB 是为桌面、浏览器和更新预留的示例容量。实测使用已有的 30 GiB 盘。
2. 在支持 UEFI 的 x86_64 虚拟机中只连接这个空白盘和 ISO。用 Ubuntu 安装器手动创建 GPT，第一分区为 1 GiB FAT32 EFI 系统分区，挂载到 `/boot/efi`，其余容量作为第二分区，格式化为 ext4 并挂载到 `/`。使用普通桌面安装，保留 GDM 和 Wayland，创建带密码的测试账号，关闭自动登录和磁盘加密。
3. 卸载 ISO，用 Ubuntu 自带内核启动一次。确认 `lsblk -f` 所示的根分区位置、账号登录和锁屏恢复正常。网卡采用 DHCP 和自动 DNS，用 `getent hosts www.mozilla.org` 检查解析。如果使用在线媒体，在此阶段准备相应媒体依赖。
4. 从 [Mozilla](https://www.mozilla.org/firefox/all/) 取得 Linux x86_64 发行包，解压到测试用户可读写的目录，运行 `"$FIREFOX_DIR/firefox" --version` 确认路径。完整关机后再把 raw 盘交给 StarryOS，避免两个虚拟机同时写盘。

镜像、测试账号密码和 Firefox 二进制均由运行者保存在仓库外。本应用需要外部磁盘、KVM 和人工交互，已从 `starry app qemu --all` 排除。

## 2. 启动与验收

`build-x86_64-unknown-none.toml` 开启 UEFI、NVMe、VirtIO 网络、图形和输入。启动工具会追加一个含 StarryOS 的 EFI 系统分区，QEMU 将它连接为 `ide0-hd0`。`ide-hd.bootindex=0` 让固件优先加载该分区，随后由 StarryOS 挂载 NVMe 上的 Ubuntu 根分区。显式传入 `--rootfs-write-policy discard`，避免交互测试更改保留到原始系统盘。

当前 VirtIO 驱动尚未实现硬件光标队列。此软件图形配置通过 `systemd.setenv=MUTTER_DEBUG_DISABLE_HW_CURSORS=1` 选择 Mutter 46.2 已有的软件光标路径，使图像提交不依赖硬件光标操作；内核仍保留不支持该操作时的错误返回。该变量需要在 greeter 和用户 GNOME Shell 启动前传入，运行时应核对实际环境。它是 Mutter 的版本相关选项，更换发行版或 Mutter 版本后需要重新验证，源码依据为 [Mutter 46.2](https://github.com/GNOME/mutter/blob/46.2/src/backends/native/meta-cursor-renderer-native.c#L1266)。

### 2.1 启动命令

先把 `UBUNTU_DESKTOP_DISK` 设置为实际系统盘的绝对路径，再从仓库根目录执行命令。默认配置用 GTK 展示画面，串口日志留在命令窗口。

```bash
UBUNTU_DESKTOP_DISK=/absolute/path/to/ubuntu-desktop.raw
cargo xtask starry qemu --arch x86_64 \
  --config apps/starry/ubuntu-desktop/build-x86_64-unknown-none.toml \
  --qemu-config apps/starry/ubuntu-desktop/qemu-x86_64.toml \
  --rootfs "$UBUNTU_DESKTOP_DISK" \
  --rootfs-write-policy discard
```

宿主没有图形会话时，可以在该配置的副本中选择 QEMU VNC 显示，保留其余客户机参数和根盘写入策略。录制应同时包含启动命令、串口日志和虚拟机画面。

### 2.2 实际客户机操作

通过 GDM 正常登录，确认 `loginctl` 的图形会话类型是 `wayland`；首次欢迎页可以正常关闭，再打开终端执行 `echo OK`，同时检查输出和新的命令提示符。Firefox 使用 Mozilla 官方原始发行文件，按其解压位置设置 `FIREFOX_DIR`，通过 `MOZ_ENABLE_WAYLAND=1 "$FIREFOX_DIR/firefox"` 启动。

播放带时间码的本地静音 WebM 测试视频，观察图案与时间码是否同步变化。可用 QEMU 用户网络从客户机访问宿主回环 HTTP 服务，例如 `http://10.0.2.2:18736/`。首次启动需先完成欢迎页，确认播放器可见后再采样。Bilibili 等在线站点需单独验证。播放证据记录 `requestVideoFrameCallback`、媒体时间和 `getVideoPlaybackQuality()` 的原始值；`totalVideoFrames` 包含丢弃帧，不能当作成功解码或显示的帧数。等待以页面、画面、服务状态或进程退出为条件；测试预算是故障截止时间，不作为固定启动延时。

### 2.3 锁屏与恢复

在终端保留一个可辨认的窗口，使用 Super+L 锁屏，再按键唤醒。确认出现密码提示，使用测试账号解锁。在原终端再次执行 `echo UNLOCKED`，检查输出和提示符。分别保存登录后的会话类型、终端输出、锁屏、恢复后的窗口和播放中的连续画面。不要记录密码或把个人信息提交到仓库。

## 3. 验收边界

本应用把已有的 GNOME、Wayland 和浏览器放在同一个会话中运行，验证跨进程的输入、显示和会话恢复。设备级用例单独通过仍需进行上述交互。系统盘、浏览器版本、媒体来源和运行结果随 PR 记录。Mozilla 解压版与 Snap、静音播放与音频输出、软件渲染与硬件加速分别验收。
