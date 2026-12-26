---
sidebar_position: 0
sidebar_label: "环境准备"
---

# 环境准备

ArceOS、Starry 和 Axvisor 共用同一套宿主工具链、QEMU 环境和 `cargo xtask` 命令入口。

:::tip 快速开始

在支持项目技能的智能体中打开 TGOSKits 仓库，发送 `$studio 运行 Starry`。在浏览器所在电脑的终端执行返回的一行命令，从总览打开运行中的实验。看到 Shell 提示符后点击「接管输入」即可操作。[复制提示词或终端命令](/agent)

:::

使用 Studio 时，Linux 开发机除了下表中的工具，还需要 Python 3、Node.js（推荐 24）和 npm。智能体需要支持仓库中的项目技能。远程访问时，浏览器所在电脑只需能通过 SSH 登录开发机。直接在终端运行 QEMU 可跳过 Studio 安装。

```mermaid
flowchart LR
  A[环境准备] --> B[QEMU 验证]
  B --> C{选择系统}
  C --> D[ArceOS]
  C --> E[Starry]
  C --> F[Axvisor]
```

## 1. 环境

首次上手建议使用预构建容器。三种方式都使用同一份 TGOSKits 源码，差别在于谁准备宿主工具链。

| 方式 | 适用场景 | 成本 |
| --- | --- | --- |
| 预构建容器 | 第一次启动系统，或希望使用与容器 CI 同类的工具链 | 需要 Docker 和访问镜像仓库，下载后即可检查环境 |
| 本地构建容器 | 需要修改 `tools/containers/Dockerfile`，或按当前源码中的版本构建镜像 | 初次构建需要下载依赖和编译 QEMU 等工具，占用较多时间和空间 |
| 手动安装 | 已有 Linux 工具链，或需要在宿主直接调试 | 自行维护 QEMU、Rust 和额外构建依赖 |

### 1.1 最低要求

下表列出三套系统 QEMU 路径共用的最低环境要求；板级烧录、Guest 制作和厂商工具链不在此范围内。

| 项目 | 要求 |
|------|------|
| 操作系统 | Linux x86_64（推荐 Ubuntu 22.04+ / Debian 12+） |
| 源码和网络 | Git，可访问 GitHub 和所选方式需要的镜像、软件包或源码仓库 |
| Rust 工具链 | 由仓库 `rust-toolchain.toml` 管理 |
| QEMU | 推荐 11.1.1，与仓库容器镜像和 CI 环境一致 |
| 磁盘空间 | 建议至少 20 GB（工具链、QEMU、构建产物、rootfs、Guest 镜像） |

在宿主机克隆仓库，并从仓库根目录执行后续命令。已有检出时，直接进入该检出目录。根目录包含 `Cargo.toml`、`rust-toolchain.toml` 和 `.cargo/config.toml`。

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits
```

### 1.2 容器环境

先按发行版安装 Docker Engine，并在宿主机运行 `docker run --rm hello-world`。出现 `Hello from Docker!` 表示 Docker 能启动容器。若命令无法连接 Docker daemon，检查服务是否运行以及当前账户是否有访问权限。[Docker Engine 安装说明](https://docs.docker.com/engine/install/)

标准镜像由 `tools/containers/Dockerfile` 构建，已包含 QEMU、Rust 和交叉工具链。拉取后从仓库根目录启动容器，将源码挂载到容器的 `/workspace`。

```bash
# 拉取预构建镜像
docker pull ghcr.io/rcore-os/tgoskits-container:latest

# 启动容器，将当前工作区挂载进去
docker run -it --rm \
  -v "$(pwd)":/workspace \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest
```

进入容器后，先确认 `/workspace` 挂载的是仓库根目录，再检查运行示例所需的命令。

```bash
pwd
ls Cargo.toml rust-toolchain.toml .cargo/config.toml
rustc --version
cargo --version
qemu-system-riscv64 --version
```

预期 `pwd` 输出 `/workspace`，`ls` 找到三个文件，Rust 和 Cargo 输出仓库锁定的 nightly 工具链版本，QEMU 输出 `QEMU emulator version 11.1.1`。找不到配置文件时，回到宿主机的仓库根目录重跑 `docker run`。工具存在后可继续验证[命令入口](#3-命令入口)。第一次执行项目命令仍可能下载源码依赖。

若 `docker pull` 失败，检查宿主机能否访问 `ghcr.io`。容器工具版本与当前检出不一致时，可以使用下一节按当前源码构建。完整工具清单与镜像发布规则见[容器发布说明](../ci/publishing/containers)。

### 1.3 本地构建容器

在仓库根目录运行 `docker build`，使用当前检出中的 Dockerfile 和工具链版本。镜像构建完成后会标记为 `tgoskits-env`，启动后同样使用上一节的检查命令验证 `/workspace`。

```bash
docker build -t tgoskits-env -f tools/containers/Dockerfile .
docker run -it --rm -v "$(pwd)":/workspace -w /workspace tgoskits-env
```

### 1.4 手动安装

在 Ubuntu 或 Debian 宿主机上安装 Rust 和基础工具，并通过发行版软件包取得 QEMU。以下软件包覆盖快速上手所需的常用工具，额外的 C 用例、固件和客户机资产依各系统文档准备。

```bash
# 1. 安装 Rust（会按仓库 toolchain 自动切换）
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
. "$HOME/.cargo/env"

# 2. 安装基础构建工具（Ubuntu / Debian）
sudo apt update
sudo apt install -y build-essential cmake ninja-build pkg-config dosfstools python3

# 3. 安装发行版提供的 QEMU
sudo apt install -y qemu-system-arm qemu-system-misc qemu-system-x86

# 4. 安装常用 Rust 辅助工具
cargo install cargo-binutils
```

安装后在仓库根目录执行 `rustup show active-toolchain`，应显示 `rust-toolchain.toml` 指定的 nightly。随后按下一节检查 QEMU。如果发行版没有所需的 `qemu-system-*` 或要复现容器中的 QEMU 版本，使用预构建容器。

## 2. QEMU 支持

QEMU 运行需要同时满足板卡配置支持目标架构、Rust target 可用以及宿主机存在对应的 `qemu-system-*` 程序。

### 2.1 架构支持

仓库中的板卡配置通过 target triple 选择架构实现，并由对应的 `qemu-system-*` 程序提供虚拟平台。下表中的组合均有现成配置或测试路径支撑，也是快速上手文档采用的标准名称。

| 架构 | 常见 Target Triple | 常用 QEMU |
|------|--------------------|-----------|
| `riscv64` | `riscv64gc-unknown-none-elf` | `qemu-system-riscv64` |
| `aarch64` | `aarch64-unknown-none-softfloat` | `qemu-system-aarch64` |
| `x86_64` | `x86_64-unknown-none` | `qemu-system-x86_64` |
| `loongarch64` | `loongarch64-unknown-none-softfloat` | `qemu-system-loongarch64`；Axvisor 需要 LVZ 版本 |

### 2.2 验证 QEMU

以下命令验证四种架构的模拟器是否存在并输出版本。仓库容器和 CI 使用 QEMU 11.1.1。

```bash
qemu-system-riscv64 --version
qemu-system-aarch64 --version
qemu-system-x86_64 --version
qemu-system-loongarch64 --version
```

每个已安装的模拟器都会输出以 `QEMU emulator version` 开头的一行。出现 `command not found` 时，检查目标架构的 QEMU 是否已安装且位于 `PATH`。机器类型、固件和镜像是否可用，要用后续的系统启动命令验证。

### 2.3 Axvisor LoongArch64 LVZ

Axvisor 的 LoongArch64 路径依赖 LVZ 虚拟化扩展，标准 QEMU 无法运行该配置。项目使用专用的 [QEMU-LVZ](https://github.com/Hengyu-Yu/QEMU-LVZ)，并提供已经包含该二进制、LoongArch OVMF 和交叉工具链的容器镜像。

```bash
docker pull ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest
docker run --rm -it \
  -v "$PWD:/workspace" \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest
```

进入容器后再执行 Axvisor 的 `config ls`、`defconfig qemu-loongarch64` 和 `qemu` 命令。其他系统的 LoongArch64 QEMU 路径不要求 LVZ 扩展，仍可使用标准 `qemu-system-loongarch64`。

## 3. 命令入口

在 TGOSKits 仓库根目录执行以下命令。根目录的 `.cargo/config.toml` 将 `cargo xtask`、`cargo arceos`、`cargo starry` 和 `cargo axvisor` 映射到仓库内的 `tg-xtask` 软件包。即使只传 `--help`，Cargo 首次运行时也要先编译这个宿主工具。

```bash
cargo xtask --help
cargo starry --help
```

两个命令都应显示 `Usage:` 和子命令列表。若 Cargo 报 `no such command: xtask` 或 `no such command: starry`，用 `pwd` 和 `ls .cargo/config.toml` 确认当前目录。若停在依赖下载阶段，检查网络和依赖仓库访问权限。

各系统使用 `config ls` 查询预设，`defconfig` 选择默认构建配置。首次启动的命令和成功标志见对应指南。

| 目标 | 文档 | 常用命令 |
|------|------|----------|
| ArceOS | [ArceOS 快速上手](./arceos) | `cargo arceos defconfig qemu-riscv64` |
| Starry | [Starry 快速上手](./starry) | `cargo starry defconfig qemu-riscv64` |
| Axvisor | [Axvisor 快速上手](./axvisor) | `cargo axvisor defconfig qemu-aarch64` |
