# TGOSKits 镜像命令设计

本设计对应 [#3595 的命令提案](https://github.com/rcore-os/tgoskits/issues/3595#issuecomment-8089370343)。公共层共享镜像目录、下载和校验，系统层分别装配 StarryOS、Axvisor，使用者各自持有可写盘。首期实现公共命令和 StarryOS 四架构 BusyBox 与双架构 Ubuntu Live ISO。安装器、Axvisor 制作命令和开发板整盘属于后续设计。

## 1. 远端资源

镜像名标识可下载的归档。归档里可能是一份根文件系统、一组客户机启动文件，或带分区表的整盘。决定能否用它制作 ISO 时，需要检查实际内容和目标架构。

### 1.1 可拉取清单

2026-12-26 核对的 [默认清单](https://github.com/rcore-os/tgosimages/blob/main/registry/default.toml) 引用 [v0.0.19](https://github.com/rcore-os/tgosimages/blob/main/registry/v0.0.19.toml)。共 26 个名称，条目版本均为 `0.0.19`。表中 `<arch>` 分别代表 `aarch64`、`loongarch64`、`riscv64`、`x86_64`，有例外时单独列出。

| 内容 | 可传给 pull 的名称 | 数量 | 当前默认解包结果 |
| --- | --- | ---: | --- |
| Alpine 根盘 | `rootfs-<arch>-alpine.img` | 4 | 可修改的镜像文件 |
| BusyBox 根盘 | `rootfs-<arch>-busybox.img` | 4 | 可修改的镜像文件 |
| Debian 根盘 | `rootfs-<arch>-debian.img`，缺少 `loongarch64` | 3 | 可修改的镜像文件 |
| Orange Pi Jammy 根盘 | `rootfs-aarch64-orangepi-jammy.img` | 1 | 可修改的镜像文件 |
| BusyBox 内存根 | `initramfs-<arch>-busybox.cpio.gz` | 4 | 包含压缩 cpio 的目录 |
| QEMU 客户机资源 | `qemu-<arch>` | 4 | 多个客户机的文件目录 |
| 板卡客户机资源 | `orangepi`、`phytiumpi` | 2 | 板卡资源目录 |
| 板卡整盘 | `orangepi-5-plus.img`、`phytiumpi.img` | 2 | 通用归档解包目录 |
| 板卡根分区 | `phytiumpi.rootfs.ext2` | 1 | 通用归档解包目录 |
| 板卡 StarryOS 资源 | `orangepi-5-plus-starry` | 1 | 通用归档解包目录 |

远端条目的名称、版本、架构、URL 和摘要与本机展开清单一致。抽查本机已有的 10 个归档，SHA-256 均符合清单。其余条目仅确认有登记，未逐个下载。该版本没有 x86_64 Ubuntu Desktop 系统盘、StarryOS 成品 ISO 或独立的 Axvisor 宿主 ISO。板卡 Jammy 根盘不能替代 x86_64 桌面盘。

### 1.2 实际消费者

本机的 `qemu-x86_64` 包含 Linux、ArceOS、NimbOS 的启动文件以及 NimbOS 磁盘。另一份 `initramfs-x86_64-busybox.cpio.gz` 包含可执行的 `/init`、`/bin/busybox` 和 `/bin/sh`。它既被 [StarryOS 的 OTA 测试](../../scripts/axbuild/src/test/ota/ota_qemu/payloads.rs) 使用，也被 [Axvisor 的客户机资源准备逻辑](../../scripts/axbuild/src/axvisor/rootfs.rs) 引用。若要求用户先选择系统再下载，同一个归档就会出现两套命名或归属。

[镜像存储](../../scripts/axbuild/src/image/storage.rs) 的 `ensure_rootfs_image_name()` 只把 `rootfs-*.img` 识别为受管根盘。文件名以 `.img` 结尾并不能说明它是根分区。物理格式、使用角色和下载方式需要分别判断。表格用于解释当前清单，程序不内置这 26 个名称，也不靠描述文字推断格式。

## 2. 命令边界

命令按资源和系统分组。后续开发板通过系统下的构建参数选择，避免为每种介质新增顶层命令。

```text
cargo xtask images
├── registry
│   ├── ls
│   └── pull
├── rootfs
│   ├── build
│   ├── resize
│   └── pack
├── starry
│   ├── ls
│   └── build
├── axvisor（规划）
│   ├── ls
│   └── build
└── check
```

公共层处理已有资源和独立文件系统。只有制作可启动的系统镜像时才需要选择系统。

### 2.1 公共命令

[axbuild CLI](../../scripts/axbuild/src/cli/mod.rs) 将 `images` 和兼容别名 `image` 交给同一套 [命令分发](../../scripts/axbuild/src/image.rs)。保留旧的 `image ls/pull/check/resize/pack-initramfs` 调用，不要求已有脚本迁移。新命令按资源职责分组。

```bash
# 按名称过滤远端清单，查看架构和版本
cargo xtask images registry ls --verbose '^(rootfs|initramfs)-x86_64'
# 选择该架构的默认根盘，或明确固定 Debian 版本
cargo xtask images registry pull --arch x86_64
cargo xtask images registry pull rootfs-x86_64-debian.img:0.0.19
# 下载 Axvisor 客户机资源包，仅保留已校验归档
cargo xtask images registry pull qemu-aarch64 --no-extract
# 直接提取官方 Live 桌面文件系统
cargo xtask images rootfs build --arch x86_64 --distro ubuntu --variant desktop --version 26.04
# 扩容 ext 文件系统副本，保留输入盘
cargo xtask images rootfs resize rootfs.img --size-mib 2048 -o larger.img
# 把小型目录树打包为 gzip 压缩的 newc
cargo xtask images rootfs pack ./root ./initramfs.cpio.gz --gzip
# 输出本地文件的 SHA-256
cargo xtask images check ./starry.iso
```

`pull` 保留原有 `image ready at …` 输出。指定名称时继续执行 `pull_image()` 的受管根盘和通用归档处理，`--no-extract` 只返回已校验的下载包。`--arch` 使用 [ARCH_SPECS](../../scripts/axbuild/src/context/arch.rs) 选择默认 Alpine 根盘，与名称及 `--no-extract` 互斥。指定版本按条目版本精确匹配，未指定时 [ImageRegistry::find()](../../scripts/axbuild/src/image/registry.rs) 按 `released_at` 选择。清单文件名中的 `v` 不属于本次核对的版本值。

保留 [ImageConfig](../../scripts/axbuild/src/image/config.rs) 的 `-R/-D/-E`、环境变量、`tmp/axbuild/.image.toml` 和[现有缓存规则](../docs/build/image.md)。`check` 计算摘要，提供 `--sha256` 时才核对期望值。`resize` 继续处理 ext 镜像，`pack-initramfs` 继续从目录打包 newc。这两项都不推断操作系统。单独执行公共命令无需安装 ISO 工具。

### 2.2 系统命令

系统下的 `ls` 列出本地已实现的构建组合，`registry ls` 查询远端可下载资源。系统下的 `build` 根据架构、格式和配置选择构建流程。StarryOS 首期支持两种 Live 环境，均从内存运行，关机后改动丢失。

```bash
# 查询当前源码支持的 StarryOS 镜像
cargo xtask images starry ls
# 下载 BusyBox 用户空间并构建可独立启动的光盘
cargo xtask images starry build --arch x86_64 --format iso --rootfs busybox
# 自动准备或复用 Ubuntu 内存根，构建桌面光盘
cargo xtask images starry build --arch x86_64 --format iso --rootfs ubuntu
```

后续 `images axvisor ls/build` 将按宿主和客户机配置装配，示例见第 5 节。规划中的服务器安装镜像 另按 [#2693](https://github.com/rcore-os/tgoskits/issues/2693) 验证无图形环境安装、移除介质后启动、登录和持久化。这些组合尚未注册到 CLI。

### 2.3 方案取舍

评审重点是一个资源能否被多个系统复用，以及独立修改一个客体时会不会破坏另一个。以下三种组织方式都能复用现有下载器，差异集中在调用方需要知道多少系统细节。

| 组织方式 | 使用成本与风险 | 结论 |
| --- | --- | --- |
| 仅保留手工脚本 | 无迁移成本，封装步骤和启动校验散落在本机，难以复现 | 保留原型作参考 |
| 各系统分别提供 ls 和 pull | 共享资源需要重复分类，现有无系统参数的脚本仍需兼容，缓存容易重复 | 不采用 |
| 公共获取，分系统制作 | 保持单次下载，制作时才校验系统语义，工作副本产生额外空间开销 | 推荐 |

不引入统一的 `build --os ... --format ...` 参数矩阵。Axvisor 的客户机固件、VM 配置与 StarryOS 的桌面裁剪规则没有共同语义，各自的命令可直接拒绝无效输入。

## 3. 文件系统隔离

共享范围到已校验的下载归档为止。新制作流程可以从相同归档派生不同文件系统，所有会修改文件的动作都在独立目录或写入层完成。文件系统格式由引导和挂载要求决定。

### 3.1 文件归属

下表中的 `T` 表示 Cargo metadata 给出的目标目录。现有路径承载脚本和 VM TOML 的兼容约定，新路径只服务新增流程。

| 资源 | 所有者和默认位置 | 写入规则 |
| --- | --- | --- |
| 远端下载包 | 公共 Storage 的 `download_dir` | 仅下载器校验和替换，装配时只读 |
| 兼容工作区 | 原 `pull` 的 `extract_dir`，默认 `T/axbuild/rootfs` | 保留既有解压、复用和用户修改语义 |
| StarryOS Live 根 | `T/axbuild/starry/iso/<arch>/<name>/<本次临时目录>` | 独立构造 initramfs，启动后写入内存，退出丢弃 |
| 开发板整盘 | 新增 `T/axbuild/<系统>/disk/<板型>/<介质>/` | 只在基础镜像的私有副本中替换声明的内容，保留固件和分区布局 |
| Axvisor 宿主 | 现有 `T/axbuild/axvisor/host-initramfs` 及显式宿主根盘 | 宿主归档按运行引用保存，宿主根盘单独指定 |
| 客户机启动资源 | 现有 `T/axbuild/images/<资源名>` | 保留 VM 配置引用位置，装配时读取并检查所需文件 |
| 客户机可写磁盘 | VM 配置显式指定，新增临时盘按运行 ID 和 VM ID 隔离 | 不将可写盘装入宿主归档，不让两个 VM 默认写同一文件 |

[Axvisor 的 ensure_guest_image_bundles()](../../scripts/axbuild/src/axvisor/rootfs.rs) 已将资源展开位置绑定到 VM 配置使用的目录。[bundle::attach()](../../scripts/axbuild/src/axvisor/bundle.rs) 处理客户机内核、固件、设备树和 ramdisk。客户机 ramdisk 即使被收进宿主归档，也只供对应 VM 启动使用。两层都能采用 cpio，宿主和客户机也都能用 ext4，格式相同不代表可以共用可写实例。

### 3.2 缓存与工作副本

旧 `pull` 允许用户改动已解包文件。新 ISO 构建若选择远端资源，应复用 `Storage::pull_image(spec, false)` 获取归档，按选中条目的 SHA-256 重新核对本次私有副本，再将所需内容解到空目录。禁止直接把旧 `extract_dir` 当作干净输入。指定本地文件时按用户给出的内容只读处理，明确记录来源。构建不改动原盘，不用可写硬链接代替副本。

例如同一个 BusyBox 包既可交给 StarryOS 做内存根，又可作为 Axvisor 的客户机 ramdisk。两次处理可以命中同一份下载，StarryOS 裁剪或替换 `/init` 不会影响 VM 的启动文件。现有公共解压目录不搬迁，也不自动拆分历史数据。

## 4. StarryOS 光盘制作

四种架构均支持 BusyBox，Ubuntu 桌面统一使用 26.04.1，提供 x86_64、aarch64 和 riscv64 介质。启动时只连接光驱和固件，系统从内存根运行。需要生成内存根时默认从官方 Live 光盘提取，不运行目标系统。仅导出 raw 盘时 libguestfs 可能启动辅助虚拟机。安装到磁盘涉及分区、账号创建和移除介质后的持久化，作为独立的[服务器安装需求 #2693](https://github.com/rcore-os/tgoskits/issues/2693)处理。

### 4.1 输入选择

`--rootfs` 选择用户空间（`busybox` 或 `ubuntu`），`--format` 选择产物格式。当前仅支持 `iso`，默认以 Live 模式启动。输出目录和文件名中的 `<name>` 为 `busybox` 或 `ubuntu-live`。`--arch` 决定内核目标、用户空间架构和 EFI 文件，省略时兼容原有 x86_64 用法。默认输出为 `T/axbuild/starry/iso/<arch>/<name>/starry-<name>-<arch>.iso`。

| 架构 | Ubuntu Desktop 文件 | EFI 入口 | 串口 |
| --- | --- | --- | --- |
| x86_64 | ubuntu-26.04.1-desktop-amd64.iso | BOOTX64.EFI | ttyS0 |
| aarch64 | ubuntu-26.04.1-desktop-arm64.iso | BOOTAA64.EFI | ttyS0 |
| riscv64 | ubuntu-26.04.1-desktop-riscv64.iso | BOOTRISCV64.EFI 加载 kernel.elf | ttyS0 |
| loongarch64 | 暂无 | BOOTLOONGARCH64.EFI | ttyS0 |

[输入解析](../../scripts/axbuild/src/image/input.rs)把 `--input iso:路径`、`raw:路径`、`initramfs:路径` 与原有的 `--live-iso`、`--source`、`--initramfs` 归一到同一个枚举。所有来源互斥。接收命令根据产物判断来源是否可用，避免通过后缀猜测磁盘格式。Ubuntu 导出接受 ISO 或已安装盘，Ubuntu 制盘另外接受内存根。BusyBox 从配置指定的 registry 条目获取归档，也可直接传入内存根。

```bash
# 固定 BusyBox 归档版本
cargo xtask images starry build --arch aarch64 --rootfs busybox --version 0.0.19
# 直接从本地 Live ISO 制作，原盘只读
cargo xtask images starry build --arch aarch64 --rootfs ubuntu --input iso:./ubuntu-26.04.1-desktop-arm64.iso
```

`rootfs build` 默认校验或下载官方桌面 ISO，提取 `casper/minimal.squashfs`。桌面系统依赖 Linux 的 casper 脚本装配 SquashFS，单独替换 EFI 文件无法让 StarryOS 直接复用原引导流程。因此提取精简桌面层，用 sqfs2tar 保留属主和链接，再生成 someboot 支持的内存根。整个转换无需挂载、QEMU 或运行目标程序。

未指定输入时，[prepared_root](../../scripts/axbuild/src/image/ubuntu.rs) 只复用 `T/axbuild/rootfs/ubuntu/<版本>/<变体>/<架构>/live-<原盘 SHA-256>-<导出脚本 SHA-256>.cpio.zst`。原盘或导出脚本变化后会重新生成内存根。[live_cache](../../scripts/axbuild/src/image/ubuntu.rs) 不读取旧版按架构命名的文件，也不读取同目录下的 `raw.cpio.zst` 或 `installer.cpio.zst`。缺失时调用与 `rootfs build` 相同的 `extract_live`，由准备脚本校验本地光盘或下载后校验。导出并通过[内存根检查](../../scripts/axbuild/src/image/initramfs.rs)后，通过 [publish](../../scripts/axbuild/src/image.rs) 原子发布内存根，再将副本交给制盘流程。内核编译或 ISO 封装失败时已发布的内存根仍可复用。已有内存根校验失败时直接报错，显式指定 `--input` 可绕过缓存。

[pack](../../scripts/images/ubuntu/export_live.py) 保留 Ubuntu 自带的 GDM 登录标志和 PAM 认证配置。GNOME Shell 初始化登录对话框时会加载发行版 SVG。如果屏幕只剩时钟或应用图标空白，可先检查图像解码进程能否正常启动。

Ubuntu 26.04.1 的图片加载器 Glycin 通过 Bubblewrap 启动隔离进程。排查缺失的图标时，可在客体中先读取 `/proc/sys/kernel/overflowuid` 和 `/proc/sys/kernel/overflowgid`。这两个[只读节点](../../os/StarryOS/kernel/src/pseudofs/proc/sysctl.rs)返回 StarryOS 映射未匹配时使用的默认值 `65534`。再以桌面用户执行 `bwrap --unshare-all --ro-bind / / /usr/bin/echo ok`，正常时输出 `ok`。该命令只检查进程启动，仍需打开应用列表验证图像解码。

Bubblewrap 0.11.1 通过 `RTM_NEWADDR` 添加 `127.0.0.1/8`，再通过 `RTM_NEWLINK` 启用回环接口。StarryOS 的[子网络命名空间](../../os/StarryOS/kernel/src/namespace/net.rs)为 `lo` 单独保存地址和启用状态，初始无地址且关闭。[路由 Netlink](../../os/StarryOS/kernel/src/file/netlink.rs) 根据套接字所属网络命名空间检查 `CAP_NET_ADMIN`，只支持配置 [ax-net 的默认回环地址](../../net/ax-net/src/config.rs)和切换 `IFF_UP`。子空间的操作不会修改初始命名空间的网卡配置。数据包收发仍使用共享网络栈，不能据此认定网络流量已完全隔离。

[Live 导出脚本](../../scripts/images/ubuntu/export_live.py)还为 PipeWire 服务、PulseAudio 兼容层、客户端和 WirePlumber 写入 `90-starry.conf`。StarryOS 上启用优先级继承的互斥锁初始化会返回 `ENOTSUP`，导致 PipeWire 1.6 创建数据循环失败。`AUDIO_LOOP` 保留独立的数据线程，将该线程的 `loop.prio-inherit` 设为 `false`。登录后可以用 `wpctl status` 检查客户端连接。实际播放还需要可用的音频设备。

### 桌面网络服务

Ubuntu 的 systemd-resolved 在初始化时查询网卡和地址。[路由消息实现](../../os/StarryOS/kernel/src/file/netlink.rs)在每条地址记录中返回 32 位 `IFA_FLAGS`，其低八位与消息头一致。缺少该属性时，解析服务在枚举地址阶段报告 `No data available`。可用 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/netlink-getaddr` 检查。

枚举成功后，服务在 `127.0.0.53:53` 创建 UDP 监听器时仍会收到 `ENOPROTOOPT`。慢速仿真中，相邻重启间隔可能使服务一直无法触发 systemd 的速率限制，后续启动任务持续等待。使用官方光盘生成演示账号时，导出器写入 `/etc/systemd/resolved.conf.d/90-starry.conf`，设置 `DNSStubListener=no`，同时将指向默认 stub 的 `/etc/resolv.conf` 链接改为 `../run/systemd/resolve/resolv.conf`。这样仍由服务维护上游列表。从 raw 盘导出时跳过这些设置。直接提供内存根也会保留原有内容。验证时分别检查服务启动、桌面登录和外部域名解析，隔离网络下只验证前两项。

### RISC-V 用户态

Ubuntu 26.04.1 的 init 使用标准 V 指令。选择 QEMU `rva23s64` 和 128 位向量寄存器，并通过[镜像内核配置](../../scripts/images/kernels/riscv64.toml)启用 `starry-kernel/riscv-vector` 和 `starry-kernel/riscv-zicboz`。后者允许 GNOME Shell 在用户态执行 `cbo.zero`。[用户向量上下文](starry-riscv-user-vector.md)说明中断、进程复制和信号返回时的寄存器保存范围。

### GNOME 和桌面门户的启动顺序

在 AArch64 和 RISC-V 64 的 QEMU 软件仿真中，GNOME Shell、IBus 和桌面门户有时在发出就绪通知前就超过了用户服务的启动时限。[live_configs](../../scripts/images/ubuntu/export_live.py) 为这两种架构从官方光盘提取的 Live 根生成五份配置，将 `org.gnome.Shell@.service`、`org.freedesktop.IBus.session.GNOME.service`、`xdg-desktop-portal.service` 及其 GNOME 和 GTK 后端的 `TimeoutStartSec` 设为 10 分钟。IBus 在 `gnome-session.target` 之前启动，超时后会重新初始化。服务就绪后立即继续，停止时限和登录认证保持原样。若服务确实卡住，报告启动失败也可能需要更长时间。

首次登录时，多个 GNOME 设置服务同时等待获取 D-Bus 名称。在软件仿真下，服务可能超过默认的 90 秒启动时限，触发 `Restart=on-failure`，与仍在初始化的桌面争用资源。`login_config()` 在导出 AArch64 和 RISC-V 64 官方光盘时，为 `org.gnome.SettingsDaemon.*.service` 中使用 `Type=dbus` 且没有显式设置 `TimeoutSec` 或 `TimeoutStartSec` 的服务补上 `TimeoutStartSec=5min`。取得总线名称后服务即就绪，启动卡住时最长会等待 5 分钟才触发超时。

AArch64 首次登录时，GTK 门户后端曾因 `SIGSEGV` 退出，导致首次读取配色失败。`live_configs()` 只为该架构的 `xdg-desktop-portal-gtk.service` 设置 `RestartForceExitStatus=SIGSEGV` 和 `RestartMode=direct`。启动额度允许时，后端在段错误后等待 1 秒再启动，主门户继续等待后端取得总线名称。普通非零退出和启动超时不触发这条重试规则。30 分钟内最多启动两次，首次启动、手动启动和总线激活都占用额度。此措施不能消除段错误本身。

原盘的 Ubuntu Insights 计时器从开机开始计时，首次采集和上传分别安排在第 5、8 分钟。软件仿真下用户登录时通常已经错过这两个时间点，任务会与桌面初始化争用资源。`login_config` 将这两项首次触发改到计时器激活后的第 30、33 分钟，为首次登录留出时间。后续每月采集和每周上传的周期、用户同意设置及服务本身保持不变。短暂的 Live 会话可能在首次触发前结束。

只延长时限时，RISC-V 的三个门户服务都显示 `active`，但读取配色仍返回 `UnknownMethod`。后端启动完成后重启主门户，同一请求成功。因此主门户通过 `Wants=` 拉起两个后端，用 `After=` 等待它们的启动任务结束。这两个后端使用 `Type=dbus`，正常情况下在取得各自的总线名称后就绪。一个后端启动失败时，主门户仍有机会使用另一个后端。验收时应在首次登录后直接[查询桌面接口](../docs/build/image.md#36-检查桌面门户)，避免手动重启掩盖启动顺序问题。




需要复现已安装系统时，`rootfs build --input raw:路径` 只读导出给定盘。x86_64 还可用 `--installer` 复用[Ubuntu 准备脚本](../../scripts/images/ubuntu/prepare.sh)的演示盘，缺盘时使用 KVM 和 NoCloud 自动安装到独立的 40 GiB 稀疏文件。只有收到完成标记并正常关机才发布新盘。该路径独立于默认的免虚拟机制作流程。

### 4.2 内核与用户空间装配

[构建配置](../../scripts/images/recipes.toml)由工作区在运行时提供。`targets` 记录启动方式、目标内核配置路径、EFI 文件名、PE 和 ELF 机器编号及 BusyBox 条目。`ubuntu` 记录桌面版本、可使用安装器的架构和各架构的官方介质地址及 SHA-256。新增一条 Ubuntu 介质记录前，需要确认它满足现有精简桌面层和账号约定。增加配置不能代替架构移植和启动验证。

[配置加载器](../../scripts/axbuild/src/image/recipe.rs)核对架构、介质和摘要格式。`starry ls` 只为有对应介质的目标列出 Ubuntu。制盘时再检查内核配置解析出的目标架构、用户空间 ELF 和 EFI 应用头。配置文件与脚本均在运行时查找，axbuild 作为独立软件包编译时无须 TGOSKits 源码树。

[Ubuntu 模块](../../scripts/axbuild/src/image/ubuntu.rs)负责准备独立内存根，调用[发行版导出脚本](../../scripts/images/ubuntu/export_live.py)。[桌面示例](../../apps/starry/ubuntu-desktop/prepare.sh)保留兼容入口。[Live 命令](../../scripts/axbuild/src/image/live.rs)复用 registry 和内核构建接口，再调用 [StarryOS 光盘脚本](../../os/StarryOS/scripts/live_iso.py)装配固件载荷。

```mermaid
flowchart LR
    A[BusyBox 归档] --> B[校验内存根]
    K[已校验的 Ubuntu Live 光盘] --> M[提取精简桌面层]
    M --> B
    B -->|默认 Ubuntu 来源| N[按版本、变体、架构和摘要缓存]
    K --> L[可选的 x86_64 KVM 安装]
    L --> C[Ubuntu raw 盘]
    C --> D[只读导出和裁剪]
    D --> B
    E[StarryOS 内核 ELF] -->|direct-efi| F[EFI 内核]
    E -->|axloader| P[EFI 加载器和内核 ELF]
    P --> G
    B --> G[FAT32 启动映像]
    F --> G
    H[Live 启动参数] --> G
    G --> I[ISO 临时文件]
    I --> J[回读检查和发布]
```

[StarryOS 构建链](../../scripts/axbuild/src/starry/mod.rs)按目标选择 [x86_64](../../apps/starry/ubuntu-desktop/build-x86_64-unknown-none.toml)、[aarch64](../../apps/starry/ubuntu-desktop/build-aarch64-unknown-none-softfloat.toml)、[riscv64](../../scripts/images/kernels/riscv64.toml) 或 [loongarch64](../../scripts/images/kernels/loongarch64.toml) 配置。选择 `direct-efi` 时，rust-objcopy 导出可由固件执行的内核。选择 `axloader` 时，[构建器](../../scripts/axbuild/src/image/live.rs)编译加载器，内核仅去除调试信息，保留 [ESP 加载流程](../../bootloader/axloader/src/loader/esp.rs)解析入口所需的符号表。

[内存根检查](../../scripts/axbuild/src/image/initramfs.rs)逐个解析 gzip 成员和 zstd 帧。每段必须包含完整的 newc 归档，路径索引跨段保留。检查按照客户机根目录解析目录和文件符号链接，验证 BusyBox 的 `/init`、`/bin/sh` 或 Ubuntu 的 `/sbin/init`、桌面程序，并核对 BusyBox 或 systemd 的 ELF 机器类型。

导出器在 Live 路径中为精简桌面添加演示账号和主目录。在 raw 路径中用 libguestfs 只读访问演示盘，在私有目录保存 tar，避免在宿主机以 root 身份展开。它核对 Ubuntu 版本、systemd 的 ELF 架构和演示账号，排除个人目录内容、主机密钥、网络配置、日志和 Linux 模块，清空挂载配置和机器标识。保留文件属主、权限和符号链接，硬链接展开为独立文件。与普通 `rootfs pack` 的全 root 目录树不同，桌面按卷压缩，内存用量随分卷和条目数增长。产物仍包含演示账号的密码散列，过滤规则无法保证任意来源的盘适合分发。只用专用测试盘，分发前另行审查。

### 4.3 引导布局

制盘工具使用 `mkfs.fat` 和 mtools 生成 FAT32 启动映像，通过 `xorriso` 将它放入 ISO9660 卷内的 `boot/efi.img`，并登记为 El Torito UEFI 无仿真引导项。沿用本项目 someboot 的[固件载荷读取方式](../../platforms/someboot/src/source/efi/payload.rs)，各启动文件必须在同一个可读的 EFI 文件系统中。

| FAT32 中的位置 | 构建检查 |
| --- | --- |
| `EFI/BOOT/BOOT*.EFI` | 对应架构的 EFI 内核或 axloader，核对 PE 机器类型和 EFI 应用子系统 |
| `EFI/BOOT/kernel.elf` | 仅 axloader 路径使用，保留 `efi_pe_entry` 定义 |
| `EFI/BOOT/cmdline.txt` | UTF-8、无 NUL、最多 4095 字节，不携带外部磁盘的 `root=` |
| `EFI/BOOT/initramfs.cpio` | 非空，存储长度不超过 1 GiB，实际压缩格式由内容识别 |

命令行上限取自 [MAX_CMDLINE](../../platforms/someboot/src/handoff/mod.rs)。压缩后的总限制来自 `MAX_UEFI_INITRAMFS_BYTES`，另需满足 [ax-fs-ng 解包器](../../fs/ax-fs-ng/src/initramfs.rs) 的解压限制。Ubuntu 可按约 240 MiB 的未压缩目标大小切分独立 newc 归档，每卷都有结束条目，分别压成 zstd 帧后串接。按完整条目分卷，单帧解压最多 1 GiB，zstd 窗口最多 32 MiB。分卷无法消除固件对总长度的限制。

### 4.4 输出与失败恢复

构建在输出目录内创建私有临时目录。输入和目标独立，已存在的输出或符号链接会触发错误。ISO 回读时用 xorriso 提取 EFI 映像，再用 mtools 逐字节核对全部启动文件。成功后通过同一文件系统的硬链接原子发布，并打印路径、长度及 SHA-256。并发构建同一目标时只有一个能发布。失败返回非零，常规错误会清理临时目录。宿主机需为导出的 tar、临时文件和回读副本预留空间。

将来发布成品时，可按现有通用归档规范把 ISO 和摘要文件装入 tar.xz，再单独登记到 tgosimages。这样 `pull` 返回解包目录，`--no-extract` 返回外层归档，registry 的 SHA-256 校验外层归档。裸 ISO 下载需要另行定义存储行为，本期不修改 registry 格式。

## 5. 开发板整盘

开发板需要把启动固件、系统载荷、设备树和文件系统放到板上引导程序能找到的位置。建议优先支持从已验证的整盘模板制作新的 raw 文件，沿用原盘的分区表和引导区。独立根分区、FIT 文件和客户机资源包均可作为装配输入，只有整盘通过回读检查后才作为 raw 产物交付。

### 5.1 板型与介质

`--board` 指定仓库已有板型标识，`--medium` 区分同一板型的 SD、eMMC 等启动布局。命令按系统、板型和介质查找受支持的组合，由板级配置确定架构和允许的载荷。不能仅凭 `aarch64` 或下载名推断适配关系。以下命令展示候选接口，示例中的 SD 支持仍需逐板验证。

```bash
# 为 StarryOS 替换系统根分区（规划）
cargo xtask images starry build --format raw --board orangepi-5-plus --medium sd \
  --base ./orange-base.img --rootfs ubuntu --input raw:./starry-rootfs.img --output ./starry-opi5.img

# 为 Axvisor 装配宿主和指定客户机（规划）
cargo xtask images axvisor build --format raw --board orangepi-5-plus --medium sd \
  --base ./orange-base.img --vmconfig ./linux.toml --output ./axvisor-opi5.img
```

`--base` 指向已解包且符合板级配置的整盘文件。StarryOS 用 `--rootfs` 选择用户空间，计划从 `--input raw:路径` 提供的磁盘提取根分区。Axvisor 通过可重复的 `--vmconfig` 选择客户机，宿主根盘单独使用 `--host-rootfs`，省略时沿用已验证的宿主根。VM 所需的可写磁盘由 VM 配置指定，禁止把宿主根隐式分给客户机。两个例子共用基础镜像的前提是两种系统都已验证该模板。

首批板级配置可从已有资源中选择。执行 `cargo xtask images registry pull orangepi-5-plus.img:0.0.19` 下载后返回目录，用户从中选择整盘文件传给 `--base`。已有成品是否适合作为基础镜像由板级配置校验。即使下载成功，仍可能缺少目标系统所需的引导程序或启动项。

### 5.2 板级配置

建议由 TGOSKits 在运行时提供板级配置，axbuild 负责解析和校验。每个板型与介质共用一份布局描述，各系统只声明自己的构建预设、载荷和安装位置。已有内核配置、VM TOML 和固件模板仍是各自字段的权威来源，板级配置引用它们，不复制其中的地址或驱动列表。

| 配置负责的内容 | 需要明确的约束 | 缺失时的处理 |
| --- | --- | --- |
| 基础镜像身份 | 板型、介质、架构、支持的模板版本及摘要、最小容量 | 拒绝未登记的模板，列出允许的版本 |
| 磁盘布局 | 分区表类型、扇区大小、分区标识及文件系统、引导保留区 | 分区越界、重叠、标识不唯一或容量不足时停止 |
| 启动契约 | 依赖板载还是盘上固件，启动项选择、载荷格式、DTB 来源和根分区定位 | 缺少固件、启动项仍指向旧内核或根参数不匹配时停止 |
| 允许修改的范围 | 启动分区内指定文件、可替换的根分区、客户机资源目录 | 未声明区域保持原样，装配后逐项回读 |
| 系统载荷 | StarryOS 的内核和用户空间，或 Axvisor 宿主与按 VM ID 组织的资源 | 拒绝混用系统参数、资源冲突和缺失的客户机文件 |

首版只支持已确认的模板和定长分区，根分区容纳不下时报告所需空间与可用空间。整盘、分区文件及原始固件的写入方式各异，不向用户暴露任意扇区写入参数。依赖 SPI 中已有固件的镜像要在构建结果中列出固件前提，不能宣称空板可直接启动。

### 5.3 现有构建器的分工

[tgosimages 的 Orange Pi 5 Plus 脚本](https://github.com/rcore-os/tgosimages/blob/e9a3111157246ddcd9b57dd0d5a30b2e2ac033f4/scripts/platform/orangepi-5-plus.sh) 已通过 `rootfs_compose_disk_guest` 将基础镜像、宿主文件、嵌套根盘和 Axvisor 启动载荷装配成整盘。[Phytium Pi 脚本](https://github.com/rcore-os/tgosimages/blob/e9a3111157246ddcd9b57dd0d5a30b2e2ac033f4/scripts/platform/phytiumpi.sh) 将 `sdcard.img` 和 `rootfs.ext2` 分别发布为 `phytiumpi.img` 和 `phytiumpi.rootfs.ext2`。建议先用 Orange Pi 验证同板双系统分工，再用 Phytium Pi 验证整盘与根分区的类型检查。两块板无需采用同一分区编号或文件系统。

tgosimages 继续维护厂商基础镜像制作、板级装配工具和版本发布。xtask 负责选择已验证的输入、构建本地载荷、调用固定版本的装配工具并校验结果。若现有脚本依赖整套源码树，先提取可独立调用的文件输入输出接口，再开放对应板型。工具由运行时显式提供，禁止依赖开发者机器上的相邻仓库或自动执行下载包内的脚本。

StarryOS 复用[现有板型构建请求](../../scripts/axbuild/src/starry/mod.rs)及 `fit_its` 对应的 `uimage_generation_plan()`。现有 [Orange Pi U-Boot 配置](../../os/StarryOS/configs/board/orangepi-5-plus-uboot.toml) 提供运行时串口和设备树路径，无法单独确定 SD 卡布局。Axvisor 复用 `bundle::attach()` 和客户机资源解析，区分宿主设备树与[客户机配置](../../os/axvisor/configs/vms/orangepi-5-plus/linux-smp1.toml)中的设备树、根设备及载荷路径。构建整盘不依赖先开放独立的 `bundle` 命令。

### 5.4 装配与交付

先解析配方并检查基础镜像摘要和布局，再生成系统载荷。装配工具在独立副本中更新声明的分区或文件，保留其余区域以及原有分区标识。若替换文件系统会改变 UUID，必须同时验证所有挂载配置和引导引用，无法保证一致就拒绝输出。

发布前重新打开成品，逐一核对分区范围、引导保留区摘要、启动项、内核及 DTB 摘要、根文件系统和 VM 资源。沿用第 4.4 节的输出保护，默认文件名为 `<系统>-<板型>-<介质>.img`。报告板型、介质、基础镜像版本、生成文件摘要、所需容量与外部固件依赖。输出只允许普通文件，禁止写入块设备。下载、制作、烧录和板上启动分别执行，构建命令不分配板卡或触发重启。

## 6. 落地与验收

公共命令变更影响多个系统，ISO 又涉及固件启动和用户数据。建议先审查命令边界和数据归属，再分别交付兼容入口、最小光盘、桌面配置和开发板整盘。每一阶段都能独立撤回。

### 6.1 交付顺序

首期交付[公共入口和 Live 光盘](../docs/build/image.md)，保留现有存储布局。后续先独立验证安装器，再与 tgosimages 确认板级装配接口和基础镜像版本，逐个开放通过验证的系统、板型与介质组合。

回滚时撤回新增命令或配置即可，原 `image`、`starry rootfs` 和 `axvisor build` 保持可用。无需迁移下载缓存、用户工作盘和 VM 配置。待实施评审时重点确认 Ubuntu 导出规则、允许分发的数据范围，以及当前固件和解包器上限。

### 6.2 验收证据

每个阶段只证明对应的用户结果。制作成功只表示文件已完成回读检查。独立启动、交互登录和安装后持久化分别需要不同证据，避免让开发机挂载的系统盘掩盖 ISO 缺少启动文件的问题。

| 范围 | 最小验证 | 失败判据 |
| --- | --- | --- |
| 入口兼容 | 两种拼写对同一测试 registry 获取固定版本、默认根盘和通用包，复用[现有存储测试](../../scripts/axbuild/src/image/storage/tests.rs) | 路径、校验、工作盘修改保留或退出状态发生变化 |
| 文件隔离 | 同一归档供两个系统读取，修改一份工作副本，再检查另一份、原归档及用户盘 | 出现串写，或把旧解包目录中的修改带入新 ISO |
| 封装失败 | 用缺失入口、超限归档和已存在输出验证发布边界 | 报成功、留下正式半成品或覆盖输入 |
| 独立启动 | 对应架构的 QEMU、全新 OVMF 或 AAVMF 变量、仅挂一张只读 DVD，不附加外部 ESP、系统盘或直接内核 | 未从 DVD 启动，或 BusyBox 无法进入可交互 Shell |
| Ubuntu 桌面 | 在独立 KVM 环境选择账户，观察密码框，人工登录并打开终端，冷启动复测 | 黑屏、GDM 超时、输入无效，或仅显示账户列表 |

开发板阶段先使用临时整盘文件验证装配，再按单个板型开展真板验收。两类验证分别保留证据，构建成功不代表实板可启动。

| 范围 | 最小验证 | 失败判据 |
| --- | --- | --- |
| 板级装配 | 从同一基础镜像分别制作两种系统的整盘，回读允许修改的内容和受保护区域，验证错误板型、误传分区和容量不足的拒绝行为 | 原盘被修改、保留区变化、内容串用或错误输入仍产生正式文件 |
| StarryOS 实板 | 在另行授权的测试介质上冷启动，核对加载的本次内核、目标根盘和交互 Shell | 依赖临时串口传入内核、回退到原盘系统或挂错根 |
| Axvisor 实板 | 确认宿主从目标介质启动，按配置启动指定 VM，核对客户机资源和可写盘归属 | 只验证宿主、客户机使用了错误设备树或磁盘、依赖未声明的外部文件 |

公共验证沿用项目任务入口。桌面验收按应用单独执行，不把大盘下载加入主 CI。记录工具版本、构建耗时、峰值内存、临时空间、ISO 大小和从启动到交互就绪的时间。此前桌面原型曾出现 GDM 验证超时，仍需单独定位，不能把一次截图或跳过网络等待视为修复。
