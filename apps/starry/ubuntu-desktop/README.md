# Ubuntu Desktop 的 Wayland 启动

本配置用 StarryOS 内核直接启动已有的 Ubuntu Desktop 系统盘。`MemoryFs`、设备节点、文件打开上下文和网络接口的兼容性修复共同服务于原装 GNOME、终端和 Firefox；用户态程序使用发行版或 Mozilla 的原始二进制。

## 1. 运行条件

本入口使用 `cargo xtask starry qemu` 的显式系统盘模式。`ArgsQemu.rootfs` 跳过默认 Alpine 镜像准备，`RootfsWritePolicy::Discard` 让本次运行的写入在 QEMU 退出时丢弃。

### 1.1 宿主机

宿主需要 x86_64、可访问的 `/dev/kvm`、QEMU 的 GTK 显示支持，以及仓库固定的 Rust 工具链。`qemu-x86_64.toml` 明确选择 KVM、4 个虚拟处理器和 8 GiB 内存；KVM 不可用时启动应报错。命令窗口显示串口日志，另一个 QEMU 窗口显示虚拟机画面。

### 1.2 发行版系统盘

使用已完成用户和桌面配置的 Ubuntu ext4 系统盘。当前验收资产是 Ubuntu 24.04.5 LTS、GPT 第二分区为 ext4，预装桌面和媒体依赖并配置了 DNS。启动配置通过 `RootSelector` 的 `/dev/nvme0n1p2` 选择该分区；使用其他分区布局时，应按实际布局修改 `cmdline` 的 `root=`。原始、无分区的 ext4 镜像对应 `/dev/nvme0n1`。

ISO 可用于事先安装发行版、准备系统盘；Starry 的本入口读取准备好的文件系统盘。镜像、测试账号密码和 Firefox 二进制均由运行者保存在仓库外。

## 2. 启动与验收

`build-x86_64-unknown-none.toml` 开启 UEFI、NVMe、VirtIO 网络、图形和输入。显式传入 `--rootfs-write-policy discard`，避免交互测试更改保留到原始系统盘。

当前 VirtIO 驱动尚未实现硬件光标队列。此软件图形配置通过 `systemd.setenv=MUTTER_DEBUG_DISABLE_HW_CURSORS=1` 选择 Mutter 46.2 已有的软件光标路径，使图像提交不依赖硬件光标操作；内核仍保留不支持该操作时的错误返回。该变量需要在 greeter 和用户 GNOME Shell 启动前传入，运行时应核对实际环境。它是 Mutter 的版本相关选项，更换发行版或 Mutter 版本后需要重新验证，源码依据为 [Mutter 46.2](https://github.com/GNOME/mutter/blob/46.2/src/backends/native/meta-cursor-renderer-native.c#L1160)。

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

访问 Bilibili 后，需要实际开始播放并观察画面变化。播放证据记录 `requestVideoFrameCallback`、媒体时间和 `getVideoPlaybackQuality()` 的原始值；`totalVideoFrames` 包含丢弃帧，不能当作成功解码或显示的帧数。等待以页面、画面、服务状态或进程退出为条件；测试预算是故障截止时间，不作为固定启动延时。

## 3. 已发现的未解决问题

以下记录区分历史成功、已确认缺陷与未完成的验收。最终提交的源码身份、ELF 哈希和实际验收结果应同时列在拉取请求正文，避免把旧提交的视频当作新提交的证明。

### 3.1 稳定性和播放

历史集成提交 `2b335c8919dca8ac506634db9f03edca52334fe2` 曾进入 Wayland 桌面、终端输出 `OK` 并运行官方 Firefox 播放 Bilibili。后续 `214f3544b8490d758de0bc3f637a3f1ebc64dbc8` 复测到达登录页，但提交密码后未达到桌面判定；GDM 登录稳定性仍需跟踪，原有部分 SettingsDaemon 启动超时也未全部解决。

此前播放观测在约 61.6 秒浏览器单调时间内，媒体时间推进约 59.3 秒，报告的 `totalVideoFrames` 增量为 1777、丢弃帧增量为 1039。同期存在宿主构建，且旧记录没有完整覆盖计数器生命周期，不能据此给出可靠的渲染帧率或性能改善结论。默认配置使用软件图形和软件光标路径；VirtIO 硬件光标仍未实现，声音尚未验收，本配置也没有加入音频设备。

### 3.2 兼容性和持续集成

Linux 进程初始化及退出、凭据和部分可选系统接口仍有未完成的兼容性范围；本集成不承诺完整 Linux ABI。`keyctl`、部分 `prctl` 选项、可选系统服务和部分 BPF/cgroup 操作仍可能产生告警，需要按实际调用和返回结果继续归因。I/O 优先级修复提供请求状态语义，块层调度优先级尚未由该修复实现。

公开 PR #3158 的既有 LoongArch `epoll-bpf-ringbuf-wake` 用例出现内核异常，根因尚未确认。x86 桌面成功不能替代该平台的失败门禁。`readlinkat` 的大缓冲区参数从 Linux `int` 到当前 `usize` 的截断差异、内存文件系统后续操作的时间更新以及 `STATX_BTIME` 也不属于已完成的出生时间修复。
