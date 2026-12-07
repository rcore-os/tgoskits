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

访问 Bilibili 后，需要实际开始播放并观察画面变化。播放证据记录 `requestVideoFrameCallback`、媒体时间和 `getVideoPlaybackQuality()` 的原始值；`totalVideoFrames` 包含丢弃帧，不能当作成功解码或显示的帧数。等待以页面、画面、服务状态或进程退出为条件；测试预算是故障截止时间，不作为固定启动延时。

## 3. 已发现的未解决问题

本节记录当前验收范围和仍需后续处理的问题。运行验收源码为 `9672bef787b9d8a60b8b80d0b619ae02870ed62b`，内核 ELF 的 SHA-256 为 `a0d2675c81c075198e46d30b553ecc8e0e3722b2c787e320363121a95cf76692`。本轮 namespace owner 修复已改变内核，旧录像与 ELF 只证明该历史提交；新 head 的桌面和 Firefox 路径仍需重新验收。

### 3.1 稳定性和播放

当前配置已实际通过正常 GDM 登录进入 GNOME Wayland 桌面，在图形终端执行 `echo OK`，以及正常锁屏、显示关闭、输入唤醒、密码解锁后再次执行 `echo OK`。greeter 和用户 `gnome-shell` 的软件光标选项都已核对为 `1`。这些结果覆盖一次完整桌面和解锁流程；历史登录等待和部分 SettingsDaemon 超时尚未全部归因，不能据此承诺长时间、多次重启的稳定性。

Mozilla 原始 Firefox 161.0 的原生 Wayland 窗口已实际访问 Bilibili 并播放视频。一次 360×640、静音观测中，浏览器单调时间推进 30.070 秒、媒体时间推进约 30.159 秒，收到 633 次视频帧回调；`totalVideoFrames` 增量为 903，`droppedVideoFrames` 增量为 27，约占 2.99%。这些浏览器计数不等于物理显示帧率，也不能代表高分辨率、全屏或长时间播放。此次原装 portable Firefox 验收不覆盖 Snap 启动入口。

VirtIO 硬件光标尚未实现，当前使用 Mutter 46.2 的软件光标。声音尚未验收，本配置也没有加入音频设备；图形硬件加速同样未得到本次验收证明。

### 3.2 兼容性和持续集成

`TaskStat::from_thread` 尚未填写 `/proc/<pid>/stat` 的第 22 项 `starttime`，当前返回零，已观察到依赖正值的用户态程序报警。后续需要在任务创建时保存不可变的出生时刻，再按 Linux `USER_HZ` 转换；读取时取当前时间或强制最小值不能修复该语义。

本集成不承诺完整 Linux ABI。可选系统服务和接口仍有告警：`systemd-sysctl`、`gpu-manager`、`avahi-daemon`、`kerneloops`、部分用户服务激活，以及 ACL、FUSE/portal 和 Tracker extraction 所需的功能仍需逐项验证。I/O 优先级修复提供请求状态和继承语义，块层调度尚未消费该状态。固定工具链下已有的部分依赖未来不兼容警告也未全部清除。

公开 PR #3158 的既有 LoongArch `epoll-bpf-ringbuf-wake` 用例出现内核异常，根因尚未确认，后续专项诊断已停止；本次 x86 桌面成功不能替代该平台门禁。最终整合 PR 的持续集成应按最终提交单独核对。`readlinkat` 的大缓冲区参数从 Linux `int` 到当前 `usize` 的差异、内存文件系统后续操作的时间更新以及 `STATX_BTIME` 也不属于已完成的出生时间修复。

### 3.3 命名空间资源管理

资源管理权限分别按 mount、network 和 UTS namespace 的 user namespace owner 判断，文件系统 context 保留创建者的 owner；初始命名空间资源仍使用原有权限检查。VFS 在拓扑锁内检查实际挂载归属，匿名挂载还需由真实 `DetachedMount` 描述符证明身份。

完整的跨 user namespace 挂载传播和继承挂载锁尚未实现。跨 owner 复制只接受没有 shared/slave 关系的树，继承挂载的修改、卸载和绑定等操作保守返回不支持；因此完整构建沙箱仍可能失败。子 network namespace 的独立接口与路由状态同样未完成，当前仅支持既有 loopback flags 的幂等请求，其他控制变更明确返回 `EOPNOTSUPP`，不会更改全局网络设备。最新精确 head 的回归与 CI 结果记录在 PR 中。
