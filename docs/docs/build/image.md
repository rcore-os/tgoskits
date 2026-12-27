# 镜像管理

axbuild 负责从 [rcore-os/tgosimages](https://github.com/rcore-os/tgosimages) 获取 rootfs 和其他运行镜像。镜像管理分为两个独立目录：

- `download_dir` 保存从 registry 指向的压缩归档，由 axbuild 校验和覆盖。
- `extract_dir` 保存解压后的工作镜像，允许构建脚本、调试工具和 QEMU 修改。

## 1. 镜像存储

下载缓存可供多个项目复用。每个项目单独配置可写文件的位置。

### 1.1 配置

axbuild 第一次读取镜像配置时会生成 `<workspace>/tmp/axbuild/.image.toml`：

```toml
registry = "https://raw.githubusercontent.com/rcore-os/tgosimages/refs/heads/main/registry/default.toml"
download_dir = "/tmp/tgosimages"
```

下载目录取系统临时目录；Linux 上默认为 `/tmp/tgosimages`。未显式配置
`extract_dir` 时，axbuild 每次从 `cargo metadata` 读取当前 `target_directory`，并使用
`<target_directory>/axbuild/rootfs`。默认值不写入 `.image.toml`，因此切换
`CARGO_TARGET_DIR` 或 Cargo 配置后不会继续绑定旧目录。

配置文件是由 axbuild 管理的本机配置，已被 `.gitignore` 忽略。读取时只关心
`registry`、`download_dir` 和可选的 `extract_dir`，其他字段不解释也不迁移。
`registry`、`download_dir` 缺失、字段类型无效或文件不是有效 TOML 时，axbuild 使用默认值重新生成；规范化回写不会写入默认 `extract_dir`。旧配置中显式记录的
`extract_dir` 仍按用户配置执行，删除或修改该项后才会采用当前 metadata target。
相对目录以 workspace 为基准。

也可以使用环境变量或命令行覆盖目录：

| 配置 | 环境变量 | 命令行 |
|------|----------|--------|
| 下载目录 | `TGOS_IMAGE_DOWNLOAD_DIR` | `-D/--download-dir` |
| 解压目录 | `TGOS_IMAGE_EXTRACT_DIR` | `-E/--extract-dir` |
| registry | — | `-R/--registry` |

目录选择优先级为：命令行、环境变量、`.image.toml` 显式配置、metadata target
默认值。Registry 没有对应环境变量，命令行优先于 `.image.toml`。

例如，把下载缓存放到持久目录，同时把可修改 rootfs 留在当前工作区：

```bash
TGOS_IMAGE_DOWNLOAD_DIR=/data/tgosimages \
  cargo xtask starry qemu --arch riscv64
```

Linux 上的默认目录结构如下：

```text
/tmp/tgosimages/
├── images.toml
└── rootfs-riscv64-alpine.img.tar.xz

<target_directory>/axbuild/rootfs/
└── rootfs-riscv64-alpine.img
```

`images.toml` 是本次获取并展开 includes 后的 registry 副本，仅用于查看和诊断，不参与 registry 新旧判断。

### 1.2 更新规则

每次创建镜像存储时，axbuild 都会获取配置中的 registry，不使用同步时间戳或过期天数。

准备 managed rootfs 时执行以下流程：

1. 从 registry 解析镜像名称、版本、下载 URL 和 SHA-256。
2. 计算 `download_dir` 中现有归档的 SHA-256。
3. SHA-256 一致时复用归档，不访问镜像下载 URL。
4. 归档不存在或 SHA-256 不一致时，重新下载并覆盖归档。
5. 只有归档本次被新增或替换，或者目标 rootfs 不存在时，才重新解压。
6. 归档未变化且 rootfs 已存在时，直接保留工作 rootfs。

因此，对 `extract_dir` 中 rootfs 的修改不会触发重新下载或重新解压。registry 指向新归档并给出不同 SHA-256 时，axbuild 才会下载新归档并重建工作 rootfs。

下载先写入同目录的 `.part` 文件，SHA-256 校验通过后才成为正式归档。校验失败的下载不会保留为正式文件。

### 1.3 固定版本调试

日常构建使用 `default.toml` 跟踪当前版本。本地需要长期修改 rootfs 时，将忽略提交的 `.image.toml` 指向不可变的版本 registry：

```toml
registry = "https://raw.githubusercontent.com/rcore-os/tgosimages/refs/heads/main/registry/v0.0.11.toml"
download_dir = "/tmp/tgosimages"
extract_dir = "/home/user/tgoskits/target/axbuild/rootfs"
```

只要该版本 registry 中的归档 SHA-256 不变，后续运行就会复用归档并保留修改后的 rootfs。升级时将 `registry` 改为另一个版本文件，或恢复为 `default.toml`。

版本 registry 和对应 release 归档发布后必须保持不可变；rootfs 内容变化时应发布新版本。

`images registry pull` 也接受 `name:version`：

```bash
cargo xtask images registry -R https://raw.githubusercontent.com/rcore-os/tgosimages/refs/heads/main/registry/v0.0.11.toml \
  pull rootfs-riscv64-alpine.img:0.0.11
```

指定版本必须存在于所选 registry 中。

## 2. 公共命令

`cargo xtask images` 统一管理远端资源、本地文件系统和系统镜像。已有脚本可继续使用 `cargo xtask image ls/pull/check/resize/pack-initramfs`，缓存和校验规则不变。

列出 registry 中的镜像：

```bash
cargo xtask images registry ls
cargo xtask images registry ls --verbose rootfs
```

准备指定 rootfs：

```bash
cargo xtask images registry pull rootfs-riscv64-alpine.img
```

按架构准备默认 rootfs：

```bash
cargo xtask images registry pull --arch riscv64
```

只下载通用镜像归档，不解压：

```bash
cargo xtask images registry pull qemu-aarch64 --no-extract
```

通用镜像默认解压到 `extract_dir/<name>`。Managed rootfs 则直接输出为 `extract_dir/<rootfs-name>.img`。

计算或校验本地文件 SHA-256：

```bash
cargo xtask images check target/axbuild/rootfs/rootfs-riscv64-alpine.img
cargo xtask images check rootfs.img --sha256 <expected-sha256>
```

`images rootfs resize` 仅支持扩容 ext 文件系统。`--size-mib` 指定扩容后的总大小。要保留原镜像，请用 `-o` 或 `--output` 指定输出文件。

```bash
cargo xtask images rootfs resize rootfs-riscv64-alpine.img \
  --size-mib 4096 \
  -o rootfs-expanded.img
```

省略 `-o` 会直接修改输入镜像。请先确认镜像可以修改或已有备份，再执行原地扩容。

```bash
cargo xtask images rootfs resize rootfs-riscv64-alpine.img --size-mib 4096
```

小型测试目录可直接打包为 newc。归档统一使用 root 属主，输出要放在源目录以外。

```bash
# 打包目录树，省略 --gzip 时输出未压缩的 cpio
cargo xtask images rootfs pack ./root ./initramfs.cpio.gz --gzip
```

## 3. StarryOS Live ISO

可为 StarryOS 制作包含 BusyBox 或 Ubuntu 桌面用户空间的 UEFI 光盘。运行 `cargo xtask images starry ls` 查看当前工作区支持的组合。宿主机需要对应的 Rust 目标构建环境、rust-objcopy、Python 3.9+、dosfstools、mtools 和 xorriso。Ubuntu 配置通过 Python 3.11+ 的 `tomllib` 读取，Python 3.9 和 3.10 需另装 `tomli`。桌面环境还需 7z、openssl、zstd 和 `sqfs2tar`（Ubuntu 软件包 `squashfs-tools-ng`）。安装介质未缓存时使用 curl 下载。

| 架构 | BusyBox 制盘 | Ubuntu Desktop 26.04 制盘 | 固件加载的程序 |
| --- | --- | --- | --- |
| x86_64 | 支持 | 支持 | StarryOS |
| aarch64 | 支持 | 支持 | StarryOS |
| riscv64 | 支持 | 支持 | axloader，随后加载同目录的 kernel.elf |
| loongarch64 | 支持 | 未配置 | StarryOS |

三个架构的 Ubuntu 26.04.1 ISO 均已通过回读校验。以下是各架构在 QEMU 中的验证进度。

- `x86_64` 在 QEMU/KVM 下只挂载光盘即可进入 GDM。选中 `Desktop Test` 后按回车，输入演示账号密码，进入 GNOME 桌面。已用 `Ctrl+Alt+T` 打开终端并执行 `whoami`，输出为 `desktop`。已确认 Ubuntu 登录标志、用户头像、桌面壁纸、程序坞及 `Super+A` 应用列表中的图标正常显示。排查方法见[图片加载隔离说明](../../design/xtask-images.md)。
- `aarch64` 使用 AAVMF 和 `-machine virt,acpi=off,gic-version=3 -cpu cortex-a72`，已完成 GDM 登录。首次登录的欢迎页显示 Ubuntu 26.04.1 LTS。桌面终端执行 `whoami` 和 `uname -m` 分别输出 `desktop` 和 `aarch64`，`Super+A` 应用列表图标可见。
- `riscv64` 使用 EDK2 和 `-machine virt,acpi=off -cpu rva23s64`，已完成 GDM 登录。首次登录的欢迎页显示 Ubuntu 26.04.1 LTS。桌面终端执行 `whoami` 和 `uname -m` 分别输出 `desktop` 和 `riscv64`，`Super+A` 应用列表图标可见。内核需保留[用户向量上下文和缓存块清零支持](../../design/starry-riscv-user-vector.md)。

两次跨架构验证均使用 4 个虚拟 CPU、8 GiB 内存、独立的可写 UEFI 变量副本、virtio-scsi 光驱和 1024×768 的 virtio-gpu。按 `Ctrl+Alt+T` 打开终端。软件仿真较慢，本次从启动到看到登录页，AArch64 约 11 分钟，RISC-V 约 18 分钟。提交密码后，登录画面可能继续停留数分钟。可在串口检查 `user-1000.slice` 和 `org.gnome.Shell@ubuntu.service` 的启动进度。测试使用隔离网络，未验证外部域名解析。桌面门户的验证范围见第 3.6 节。

在 x86_64 上，登录后执行 `systemctl --user is-active pipewire pipewire-pulse wireplumber`，三个服务均返回 `active`。未配置声卡时，`wpctl status` 只列出 `Dummy Output`，尚未验证实际音频输出。

下列命令默认从 registry 获取相应架构的 BusyBox。RISC-V 构建会额外调用 [axloader 构建流程](../../../scripts/axbuild/src/axloader/mod.rs)，需要支持 `riscv64-unknown-uefi` 的构建环境。

```bash
# 制作 RISC-V UEFI 光盘
cargo xtask images starry build --arch riscv64 --rootfs busybox
# 制作 LoongArch UEFI 光盘
cargo xtask images starry build --arch loongarch64 --rootfs busybox
```

### 3.1 选择输入

用 `--rootfs busybox` 选择命令行环境，用 `--rootfs ubuntu` 选择桌面环境。当前 `--format` 默认为 `iso`，仅支持 Live 启动。默认输出路径中的 `<name>` 分别为 `busybox` 和 `ubuntu-live`。

构建 Ubuntu 光盘时可以省略 `--input`。[内存根准备逻辑](../../../scripts/axbuild/src/image/ubuntu.rs)先查找 `<target_directory>/axbuild/rootfs/ubuntu/<版本>/<变体>/<架构>/live-<原盘 SHA-256>-<导出脚本 SHA-256>.cpio.zst`。若文件不存在，[准备脚本](../../../scripts/images/ubuntu/prepare.sh)会查找对应架构的官方桌面 ISO，缺失时自动下载，校验 SHA-256 后提取并缓存内存根。默认流程无需 QEMU 或 KVM，也不会读取已有的 raw 盘。

```bash
# 首次构建可自动下载 Ubuntu Desktop 并封装 StarryOS
cargo xtask images starry build --arch x86_64 --rootfs ubuntu
# 更换内核后复用相同内存根，另存新光盘
cargo xtask images starry build --arch x86_64 --rootfs ubuntu -o ./next.iso
```

只有官方光盘的版本、变体、架构和摘要都匹配时才自动复用。旧版的 `ubuntu-<arch>.cpio.zst` 保留在原处，可用 `--input initramfs:路径` 显式选用。已有内存根时，修改 `UBUNTU_DESKTOP_PASSWORD` 或 `UBUNTU_DESKTOP_ISO` 不会重建它。需要临时更换来源或演示密码时，可在制盘时显式指定 `--input iso:路径`，这会绕过默认内存根且不会替换它。

本地来源统一写成 `--input 类型:路径`。只按第一个冒号分隔，文件名无需符合特定后缀。路径含空格时用引号包住整个参数值。一次只能选择一个来源，旧选项仍可使用。

| 来源 | 适用命令 | 兼容写法 |
| --- | --- | --- |
| `--input iso:./desktop.iso` | Ubuntu 根文件系统制作或 Ubuntu Live 制盘 | `--live-iso ./desktop.iso` |
| `--input raw:./rootfs.raw` | Ubuntu 根文件系统制作或 Ubuntu Live 制盘 | `--source ./rootfs.raw` |
| `--input initramfs:./root.cpio.zst` | Ubuntu Live 或 BusyBox 制盘 | `--initramfs ./root.cpio.zst` |

`rootfs build` 的 `--installer` 与本地输入互斥。`starry build` 的 `--version` 可选择 BusyBox 的 registry 版本，或指定 Ubuntu 发行版系列（当前仅支持 26.04，固定使用 26.04.1 光盘）。省略时使用默认版本。该参数不能与本地输入同时使用。架构和 Ubuntu 版本由[构建配置](../../../scripts/images/recipes.toml)决定，运行 `cargo xtask images starry ls` 可查询已登记的组合。

```bash
# 用官方 RISC-V 桌面光盘制作 StarryOS Live ISO
cargo xtask images starry build --arch riscv64 --rootfs ubuntu --version 26.04
```

### 3.2 复用现有 Live 光盘

手头已有官方 Ubuntu Desktop 光盘时，直接传入 `--input iso:路径`。工具只读访问原盘，从 `casper/minimal.squashfs` 提取精简桌面，转换为内存根，配上本次编译的 StarryOS 内核及对应架构的 EFI 入口。整个过程不需要 QEMU、KVM、挂载权限或目标架构的宿主机。原盘上的 Linux 内核、GRUB 菜单和安装器不会带入新光盘。

Ubuntu 26.04 中多个命令通过硬链接共享 `/usr/bin/coreutils`。导出时将这些别名改为符号链接，避免在内存根里重复存储程序。精简桌面不提供 Snap 应用。为满足固件对内存根的 1 GiB 限制，导出器跳过 Snap 包、Linux 模块等内容。原盘中已有的 Snap 挂载单元可能在启动日志中报错。

```bash
# 本地 ARM64 桌面光盘，直接生成 StarryOS Live ISO
cargo xtask images starry build --arch aarch64 --rootfs ubuntu \
  --input iso:./ubuntu-26.04.1-desktop-arm64.iso -o ./starry-arm64.iso

# 本地 x86_64 桌面光盘
cargo xtask images starry build --arch x86_64 --rootfs ubuntu \
  --input iso:./ubuntu-26.04.1-desktop-amd64.iso -o ./starry-amd64.iso

# 本地 RISC-V 桌面光盘
cargo xtask images starry build --arch riscv64 --rootfs ubuntu \
  --input iso:./ubuntu-26.04.1-desktop-riscv64.iso -o ./starry-riscv64.iso
```

当前按架构固定三份官方光盘的 SHA-256。文件改名不影响校验，其他版本或修改过的光盘会被拒绝。首次封装使用[桌面示例](../../../apps/starry/ubuntu-desktop/README.md)的演示账号约定，可通过 `UBUNTU_DESKTOP_PASSWORD` 设置密码。公开默认密码仅适用于隔离演示。请为临时 SquashFS、未压缩 tar、内存根、光盘和回读副本预留空间。

### 3.3 单独制作内存根

只需内存根或希望提前准备离线构建环境时，可单独执行 `rootfs build`。默认从官方 Live ISO 提取，与上节使用相同的转换流程。官方 ISO 的默认缓存目录为 `${XDG_CACHE_HOME:-$HOME/.cache}/tgoskits/ubuntu-desktop`，可通过 `UBUNTU_DESKTOP_DIR` 切换，或通过 `UBUNTU_DESKTOP_ISO` 指定同版原盘。

```bash
# 查询支持的架构和构建配置
cargo xtask images starry ls
# 自动获取并校验 ARM64 Ubuntu Desktop 26.04，生成内存根
cargo xtask images rootfs build --arch aarch64 --distro ubuntu --variant desktop --version 26.04
# 复用内存根，只编译内核和封装光盘
cargo xtask images starry build --arch aarch64 --format iso --rootfs ubuntu
# 从远端 registry 获取同架构的 BusyBox，生成串口 Shell 光盘
cargo xtask images starry build --arch aarch64 --format iso --rootfs busybox
```

将 `--arch` 改为 `x86_64` 可构建 x86_64 产物。`rootfs build` 从官方光盘导出时默认写入第 3.1 节的 Live 缓存。光盘默认写入 `<target_directory>/axbuild/starry/iso/<arch>/<name>/starry-<name>-<arch>.iso`。两个命令均可通过 `-o` 另选新文件，已有文件不会被覆盖。光盘使用目标架构的 UEFI 固件启动，无需外挂系统盘。Live 会话中的写入随重启丢失。

### 3.4 导入已安装的系统

需要保留演示盘的系统配置时，可选择只读导出。输入盘必须已关机，使用 GPT，第二分区为 ext4。导出器检查发行版、架构和演示账号，使用 guestfish，后者可能启动辅助虚拟机。请勿使用个人工作盘，产物包含密码散列。以下命令按需选择。

```bash
# 从已有演示盘导出内存根
cargo xtask images rootfs build --arch x86_64 --distro ubuntu --input raw:./vm/rootfs.raw -o ./desktop.cpio.zst
# 显式复用导出的内存根
cargo xtask images starry build --arch x86_64 --rootfs ubuntu --input initramfs:./desktop.cpio.zst -o ./live.iso
# 也可以直接从演示盘制盘
cargo xtask images starry build --arch x86_64 --rootfs ubuntu --input raw:./vm/rootfs.raw -o ./desktop.iso
# 仅 x86_64，复用缓存演示盘，缺失时用 KVM 自动安装到 40 GiB 稀疏盘
cargo xtask images rootfs build --arch x86_64 --distro ubuntu --installer -o ./installed.cpio.zst
```

导入 raw 盘时，盘内 Ubuntu 的 `VERSION_ID` 必须是 `26.04`。如果默认演示目录已有旧版系统盘，请将 `UBUNTU_DESKTOP_DIR` 指向新目录后再运行安装器，已有系统盘不会自动升级或覆盖。

省略 `-o` 时，导入 raw 盘和使用安装器分别写入同架构目录的 `raw.cpio.zst` 和 `installer.cpio.zst`。这两份导出物只通过 `--input initramfs:路径` 显式使用。导出多个不同来源的磁盘时，用 `-o` 分别命名。

### 3.5 在 QEMU 中从光盘启动 Ubuntu 桌面

在有图形显示的 Linux 主机上，使用第 3.2 节生成的 StarryOS 光盘启动。示例只挂载只读光驱，UEFI 变量写入每次启动独立的副本。网络保持隔离，适合使用[桌面示例](../../../apps/starry/ubuntu-desktop/README.md)的演示账号。

在同一个 Bash 终端中按目标架构选择一组参数。AArch64 使用 AAVMF，固件目录随宿主发行版而异。

```bash
arch=aarch64
iso=./starry-arm64.iso
machine=virt,acpi=off,gic-version=3
cpu=cortex-a72
code=/usr/share/AAVMF/AAVMF_CODE.fd
vars=/usr/share/AAVMF/AAVMF_VARS.fd
```

RISC-V 64 验证使用 QEMU 11.0.2。将 `firmware` 改为存放两个已解压 EDK2 固件文件的目录。若从源码构建 QEMU，可使用构建目录下的 `pc-bios`。保持 `rva23s64` 的默认 128 位向量宽度，详见[用户态指令支持](../../design/starry-riscv-user-vector.md)。

```bash
arch=riscv64
iso=./starry-riscv64.iso
machine=virt,acpi=off
cpu=rva23s64
firmware=/path/to/qemu/build/pc-bios
code=$firmware/edk2-riscv-code.fd
vars=$firmware/edk2-riscv-vars.fd
```

选好参数后执行下面的公共命令。如果构建时用了其他输出路径，先将 `iso` 改为对应的 StarryOS 镜像。串口日志写入当前目录下的新目录，可在另一个终端用 `tail -f` 查看打印出的文件。

```bash
(
  set -eu
  state=$(mktemp -d "./$arch.XXXXXXXX")
  cp "$vars" "$state/vars.fd"
  echo "$PWD/$state/serial.log"
  qemu-system-"$arch" -machine "$machine" -cpu "$cpu" -m 8G -smp 4 -no-reboot \
    -drive if=pflash,format=raw,readonly=on,file="$code" \
    -drive if=pflash,format=raw,file="$state/vars.fd" \
    -device virtio-scsi-pci,id=scsi0 \
    -drive if=none,media=cdrom,id=dvd,readonly=on,format=raw,file="$iso" \
    -device scsi-cd,drive=dvd,bus=scsi0.0,bootindex=1 \
    -device virtio-gpu-pci,xres=1024,yres=768 \
    -device virtio-tablet-pci -device virtio-keyboard-pci \
    -netdev user,id=net0,restrict=on -device virtio-net-pci,netdev=net0 \
    -serial file:"$state/serial.log" -monitor none
)
```

登录页出现后，选择 `Desktop Test`，按回车并输入制盘时使用的密码。进入桌面后按 `Ctrl+Alt+T`，执行 `whoami` 和 `uname -m`。预期用户名为 `desktop`，架构与所选的 `arch` 一致。按 `Super+A` 可检查应用图标。关闭虚拟机后，日志和固件变量副本仍在宿主机上，Live 会话中的文件不会保留。

### 3.6 检查桌面门户

使用官方光盘构建的 AArch64 和 RISC-V 64 Live 镜像可在首次登录时检查 IBus、Ubuntu Insights 计时器和用户服务耗时。IBus 正常启动时应显示 `ActiveState=active` 和 `NRestarts=0`。两个计时器的首次触发时间分别为激活后 30 和 33 分钟，详见[启动顺序](../../design/xtask-images.md#gnome-和桌面门户的启动顺序)。

```bash
systemctl --user show -p Id -p TimeoutStartUSec -p ActiveState -p NRestarts \
  org.gnome.SettingsDaemon.{Keyboard,MediaKeys,Sharing}.service
systemctl --user show -p ActiveState -p NRestarts org.freedesktop.IBus.session.GNOME.service
systemctl --user show -p ActiveState -p NRestarts -p Result xdg-desktop-portal-gtk.service
systemctl --user list-timers 'ubuntu-insights-*'
systemd-analyze --user blame --no-pager | grep -E 'IBus|portal|Shell@|insights|SettingsDaemon'
```

键盘、媒体键和共享服务应显示 `TimeoutStartUSec=5min`。检查它们是否处于 `active`、`NRestarts` 是否为零，并在串口日志中搜索 `start operation timed out`，以覆盖登录界面和用户桌面两个阶段。多个服务可以并行启动，不能把各项耗时相加作为登录耗时。

在 AArch64 上，GTK 后端的 `NRestarts` 统计已安排的自动重启，包括随后被限流的请求。即使它为零，也可能发生过启动超时和后续激活。用 `journalctl --user -b -u xdg-desktop-portal-gtk.service` 或串口日志核对首次启动结果。如果主门户还处于 `activating`，等它就绪后再查询接口。

在首次登录后的 GNOME 终端里直接执行以下命令。先检查服务是否运行，再读取桌面设置和文件选择器接口版本。手动重启主门户会影响[启动顺序验证](../../design/xtask-images.md#gnome-和桌面门户的启动顺序)。

```bash
systemctl --user is-active xdg-desktop-portal.service \
  xdg-desktop-portal-gnome.service xdg-desktop-portal-gtk.service
gdbus call --session --dest org.freedesktop.portal.Desktop \
  --object-path /org/freedesktop/portal/desktop \
  --method org.freedesktop.portal.Settings.Read org.freedesktop.appearance color-scheme
gdbus call --session --dest org.freedesktop.portal.Desktop \
  --object-path /org/freedesktop/portal/desktop \
  --method org.freedesktop.DBus.Properties.Get org.freedesktop.portal.FileChooser version
```

Ubuntu 26.04.1 Live 正常就绪后，预期返回三行 `active`，配色值为 `uint32 0`，文件选择器接口版本为 `uint32 4`。接口版本只能证明接口已注册。若查询超时，先保存首次结果并检查各服务的启动状态，单独记录重试结果。

验证真实文件选择时，把仓库中的 [check-file-chooser.py](../../../apps/starry/ubuntu-desktop/check-file-chooser.py) 复制到客体，在已登录桌面的同一用户会话里执行 `python3 check-file-chooser.py`。脚本使用客体自带的 PyGObject，在主目录下新建临时目录和 `starry.txt`，通过 `FileChooser.OpenFile` 请求选择文件。若欢迎页遮挡窗口，先关闭欢迎页。选中该文件并点击 **Select**。只有返回的 URI 与样本一致，且重新读取的内容完全匹配时，才输出 `FileChooser readback passed`。取消、选错或超时均以失败退出，临时目录随检查结束清理。

上述检查覆盖普通桌面应用。两种架构的客体均缺少 `/dev/fuse`，独立的 `xdg-document-portal` 无法挂载文档目录，依赖该挂载的沙箱文件共享仍不可用。

文档门户依赖的挂载、文件读写和授权撤销需要分别验证，详见 [StarryOS 用户态文件系统接入设计](../../design/starry-fuse.md)。

### 3.7 验证串口登录和 Bash 初始化

从官方原盘构建的 AArch64 和 RISC-V 64 Live 镜像保留 `console-getty.service`，通过 `TTYPath=/dev/ttyS0` 让登录进程直接打开串口。旧镜像使用 `/dev/console` 时，串口登录会占用 `seat0`，导致桌面停在最后一帧，即使 GNOME 和门户服务仍显示运行中。先完成图形登录，再从串口登录同一用户并执行以下检查。

```bash
loginctl show-session "$XDG_SESSION_ID" -p TTY -p Seat
gui=$(loginctl show-seat seat0 -p ActiveSession --value)
loginctl show-session "$gui" -p Name -p Type -p Active
```

预期串口显示 `TTY=ttyS0`，不占用 `seat0`。前台会话应显示 `Name=desktop`、`Type=wayland`、`Active=yes`。保持串口连接，在桌面打开终端或执行第 3.6 节的文件选择检查，确认窗口响应输入。

从官方 Ubuntu Desktop ISO 制作 AArch64 和 RISC-V 64 Live 镜像时，`export_live.py` 给 `/etc/pam.d/login` 中读取 `/run/motd.dynamic` 的 `pam_motd.so` 加上 `noupdate`。串口登录仍可显示已有公告，首次登录时不再同步执行更新公告的脚本。密码认证、60 秒登录超时和 GDM 配置保持原样。x86_64 和从已有磁盘导出的镜像不做这项调整。

验证首次登录时，将第 3.5 节 QEMU 命令中的 `-serial file:"$state/serial.log"` 换成 `-serial stdio`，保留图形显示。等 GNOME 桌面显示后，在启动 QEMU 的终端输入演示账号和密码。若串口提示被日志覆盖，可先按回车查看提示。首次进入 Bash 后执行 `whoami` 和 `uname -m`，检查是否出现过 `login: timed out after 60 seconds`。重试可能复用缓存，验证冷启动需要重启虚拟机。

在上述两种架构的官方 Live 镜像构建流程中，`login_config` 还会调整 `/etc/profile.d/im-config_wayland.sh`。仅当 `XDG_SESSION_TYPE=tty` 且 `DISPLAY` 和 `WAYLAND_DISPLAY` 都为空时，脚本才跳过输入法探测。图形会话和会话类型未知时保留原有初始化行为。可在串口执行 `echo "$XDG_SESSION_TYPE $IM_CONFIG_ENTRY"`，纯终端应只显示 `tty`。记录首次登录耗时时，从提交用户名开始计时，到出现 Bash 提示符为止，这段时间包含认证完成后的 Shell 初始化。

如果串口反复出现 `unsupported fcntl parameters: cmd: 1027`，先确认 ISO 内的内核已支持 `F_DUPFD_QUERY`。桌面进程用它判断两个文件描述符是否共享同一次打开产生的文件对象。`sys_fcntl` 对复制的描述符返回 1，对分别打开同一路径的描述符返回 0。

如果 Bash 每次显示提示符时都报告缺少 `/proc/sys/kernel/random/uuid`，在客体终端执行以下命令，检查内核提供的两个标识符。

```bash
for i in 1 2; do
    cat /proc/sys/kernel/random/boot_id
    cat /proc/sys/kernel/random/uuid
done
```

第 1、3 行应相同，第 2、4 行应不同。`uuid_proc_file` 仅在内核随机数生成器获得可信熵后提供这两个只读节点。若两者都缺失，检查启动日志中的 `Boot entropy source` 和固件提供的随机种子。

## 4. CI 配置

自托管 runner 默认复用 `/tmp/tgosimages` 中的下载缓存，无需额外配置。需要覆盖时仍只应共享下载目录：

```yaml
env:
  TGOS_IMAGE_DOWNLOAD_DIR: /tmp/tgosimages
```

不要默认跨任务共享 `extract_dir`。其中的 rootfs 允许被测试和 QEMU 修改，共享会让不同任务互相污染。未设置 `TGOS_IMAGE_EXTRACT_DIR` 且配置文件没有显式
`extract_dir` 时，它跟随当前 Cargo metadata target。

默认 rootfs 属于 Cargo target 下的可重建产物。使用相同 target 选择执行
`cargo clean` 会删除它；若通过 `CARGO_TARGET_DIR`、Cargo 配置或显式目录切换了
target，清理时也必须使用相同选择。`.image.toml`、运行状态和日志仍保留在
`tmp/axbuild`。axbuild 不读取或迁移旧的 `tmp/axbuild/rootfs`。

## 5. 故障处理

registry 获取失败时，axbuild 会直接报错，不会用历史 registry 或固定 fallback 冒充最新版本。

归档损坏时无需手动清理；下次准备镜像会校验失败并重新下载。需要主动恢复工作 rootfs 时，删除 `extract_dir` 中对应的 rootfs 文件，再次运行准备命令：

```bash
rm target/axbuild/rootfs/rootfs-riscv64-alpine.img
cargo xtask images registry pull --arch riscv64
```

使用自定义 target 时，应删除 `<target_directory>/axbuild/rootfs` 中的对应文件。
