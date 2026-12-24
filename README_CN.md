<h1 align="center">TGOSKits</h1>

<p align="center">在一个 Rust 工作区中开发 ArceOS、StarryOS 和 Axvisor</p>

<div align="center">

[![Build & Test](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml/badge.svg)](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml)
[![Nightly Benchmarks](https://img.shields.io/badge/nightly-benchmarks-blueviolet.svg)](https://rcore-os.cn/tgoskits/benchmark/)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文 · [项目网站](https://rcore-os.cn/tgoskits/) · [项目概览](https://rcore-os.cn/tgoskits/docs/introduction/overview)

## 1. 快速开始

用 QEMU 启动 StarryOS，进入原生 Shell 自由操作，无需开发板。首次使用时，在 Linux 开发机的终端获取源码。已有仓库可直接进入根目录。

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits
```

### 1.1 用 Studio 运行

用支持项目技能的智能体打开仓库，**将下面这行发到对话框**。仓库已包含 [Studio 技能](.agents/skills/studio/SKILL.md)。

```text
$studio 运行 StarryOS
```

智能体会准备实验并启动 StarryOS。按需告诉它浏览器所在的系统、终端和 SSH 目标。把返回的一行命令粘贴到**浏览器所在电脑的终端**。在 Studio 总览打开运行中的实验，看到 `root@starry:~#` 后点击「接管输入」即可操作。刷新或离开网页会保留会话，结束时点击「停止」。

只想准备实验，发送 `$studio 配置 StarryOS`，之后在「实验」中点击「运行」。开发任务可以直接发送 `$studio 开发 RK3588 网卡驱动`。详见 [Studio 快速开始](https://rcore-os.cn/tgoskits/agent)和[本地与远程连接](tools/hardware-kit/README.md)。

### 1.2 直接在终端运行

在装好[工具链和 x86_64 QEMU](https://rcore-os.cn/tgoskits/docs/quickstart/overview)的仓库根目录执行以下命令。`defconfig` 会更新工作区默认构建配置，第二行启动系统并进入 Shell。

```bash
cargo xtask starry defconfig qemu-x86_64
cargo xtask starry qemu
```

若要自动验证 Rust Hello World，运行 `cargo xtask starry app qemu -t qemu/rust-hello --arch x86_64`。该测试检查输出后自动结束。

## 2. 开发环境

ArceOS、StarryOS 和 Axvisor 共用一套构建工具。使用 `cargo xtask` 在仓库根目录构建、启动和测试三个系统。首次安装 Studio 还需要 Python 3、Node.js（推荐 24）和 npm。

### 2.1 环境配置

项目容器镜像包含 Rust 工具链、QEMU 和常用交叉编译依赖。在仓库根目录启动容器后，可在容器内依次运行上面的 `defconfig` 和 `qemu` 命令。

```bash
docker pull ghcr.io/rcore-os/tgoskits-container:latest
docker run -it --rm \
  -v "$(pwd)":/workspace \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest
```

如果不使用容器，请至少准备 Rust、基础构建工具和常用 QEMU。完整环境说明见 [快速开始总览](https://rcore-os.cn/tgoskits/docs/quickstart/overview) 和 [容器镜像](https://rcore-os.cn/tgoskits/docs/ci/publishing/containers)。

### 2.2 QEMU 验证

下面的命令分别在 AArch64 QEMU 上启动三个系统。首次运行 StarryOS 前先准备 rootfs。

```bash
# ArceOS: 运行 Hello World
cargo xtask arceos qemu --package arceos-helloworld --arch aarch64

# StarryOS: 首次运行前准备 rootfs
cargo xtask starry rootfs --arch aarch64
cargo xtask starry qemu --arch aarch64

# Axvisor: 运行 Hypervisor QEMU 场景
cargo xtask axvisor qemu --arch aarch64
```

更复杂的系统、架构组合和硬件运行请使用 `studio` 技能。

## 3. 仓库

TGOSKits 仓库通过 Git Subtree 汇入多个独立子项目，并在根目录提供统一的构建、运行、测试和文档入口。各目录按系统、组件和工具分工。

```text
tgoskits/
├── apps/                      # ArceOS 与 StarryOS 应用包
├── benchmarks/                # 基准测试与报告
├── bootloader/                # UEFI 与平台引导程序
├── components/                # 可复用组件 crate
├── container/                 # CI 与开发容器镜像
├── drivers/                   # 可复用驱动与驱动子系统
├── fs/                        # 文件系统 crate
├── memory/                    # 内存管理 crate
├── net/                       # 网络 crate
├── os/
│   ├── arceos/                # ArceOS 模块化内核
│   ├── StarryOS/              # StarryOS Linux 兼容 OS
│   └── axvisor/               # Axvisor Type-I Hypervisor
├── platforms/                 # 平台与板卡适配 crate
├── test-suit/                 # 系统级测试用例
├── tools/                     # 仓库与开发工具
├── virtualization/            # 虚拟化支持 crate
├── xtask/                     # 根目录统一命令入口
├── scripts/                   # 仓库维护、测试和同步脚本
└── docs/                      # Docusaurus 文档站点
```

更多关于 subtree 同步、组件分层和开发约定的说明，请参考 [仓库结构与协作方式](https://rcore-os.cn/tgoskits/docs/contributing/repo) 和 [架构设计概览](https://rcore-os.cn/tgoskits/docs/architecture/overview)。

## 4. 贡献

欢迎通过 Issue 和 Pull Request 参与 TGOSKits。请根据改动范围选择贡献方式。

1. 范围明确的小 Bug 修复可以直接提 PR。暂不修复时只提 Issue 即可。较大修复和新增功能先在 Issue 中讨论，方案确定后再实现并提交 PR。
2. 基于 `dev` 开发。
3. PR 正文包含“当前问题、修改方案、测试验证”。缺陷修复还应写清触发条件、影响和复现或回归证据。
4. 按改动范围完成必要验证，在 PR 中记录实际结果和未验证范围。

报告问题、准备改动和跟进 PR 审查的步骤见[贡献指南](./docs/community/contributing.md)。

## 5. 许可证

TGOSKits 仓库整体采用 [Apache-2.0](./LICENSE) 许可证。部分 subtree 组件可能包含自己的许可证文件；如有差异，以组件目录中的许可证文件为准。
