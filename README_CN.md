<h1 align="center">TGOSKits</h1>

<p align="center">面向操作系统与虚拟化研发的一体化 Rust 工作区</p>

<div align="center">

[![Build & Test](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml/badge.svg)](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml)
[![Nightly Benchmarks](https://img.shields.io/badge/nightly-benchmarks-blueviolet.svg)](https://rcore-os.cn/tgoskits/benchmark/)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文

## 快速上手

### 给开发者

在 Linux 工作区准备仓库指定的 Rust 工具链、Node.js 22.12+ 和 npm，执行 `cargo xtask studio`。首次启动自动构建前端。打开输出中的 `url`，粘贴单独显示的两分钟一次性配对码。每份工作区独立分配端口。

- **测试用例** 可直接选择系统、目标和测例。运行 QEMU 需要对应架构的模拟器。板测可为本次运行指定本机或远程实验室。
- **实验配置** 从基础模板创建独立副本。修改后预览差异，保存并运行。**运行记录** 汇总网页、终端和智能体的输出。

[远程打开、板卡依赖与命令行示例](tools/hardware-kit/README.md)

### 给智能体

先读[仓库规则](AGENTS.md)和[硬件适配技能](.agents/skills/hardware-adaptation/SKILL.md)。可复制下面的提示。

> $hardware-adaptation 打开当前工作区的 Studio。若工作区在远端，帮我建立 SSH 转发并给出验证过的链接。从 ArceOS 的 qemu-aarch64 模板创建独立实验，运行并在页面展示日志。保留现有测试配置，返回运行引用。

## 1. 简介

TGOSKits 是一个面向操作系统与虚拟化开发的集成仓库，汇聚 ArceOS、StarryOS、Axvisor 以及共享组件、平台适配和驱动生态。仓库通过统一的 `cargo xtask` 入口组织构建、运行、调试和测试流程，适合进行组件级开发、跨系统联调和系统级验证。

项目网站：[https://rcore-os.cn/tgoskits/](https://rcore-os.cn/tgoskits/)。如果想先理解项目定位和系统关系，请从 [TGOSKits 文档](https://rcore-os.cn/tgoskits/docs/introduction) 开始。

## 2. 仓库

TGOSKits 仓库通过 Git Subtree 汇入多个独立子项目，并在根目录提供统一的构建、运行、测试和文档入口。主要目录如下：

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

## 3. 快速体验

### 3.1 环境配置

首次体验推荐使用项目容器镜像。镜像内已经包含 Rust 工具链、QEMU 和常用交叉编译依赖，与 CI 环境保持一致：

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits

docker pull ghcr.io/rcore-os/tgoskits-container:latest
docker run -it --rm \
  -v "$(pwd)":/workspace \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest
```

如果不使用容器，请至少准备 Rust、基础构建工具和常用 QEMU。推荐使用与容器和 CI 一致的 QEMU 11.1.1；发行版自带 QEMU 可用于快速体验，但如果遇到架构缺失或运行差异，请优先切换到容器环境：

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
sudo apt update
sudo apt install -y cmake make ninja-build pkg-config
sudo apt install -y qemu-system-arm qemu-system-riscv64 qemu-system-x86
cargo install cargo-binutils
```

完整环境说明见 [快速开始总览](https://rcore-os.cn/tgoskits/docs/quickstart/overview) 和 [CI 与容器镜像](https://rcore-os.cn/tgoskits/docs/build/ci)。

### 3.2 QEMU 验证

先确认常用 QEMU 命令可用，并尽量与容器和 CI 使用的 QEMU 11.1.1 对齐：

```bash
qemu-system-riscv64 --version
qemu-system-aarch64 --version
qemu-system-x86_64 --version
qemu-system-loongarch64 --version
```

随后可以用统一的 `cargo xtask` 入口快速运行三个系统路径：

```bash
# ArceOS: 运行 Hello World
cargo xtask arceos qemu --package arceos-helloworld --arch aarch64

# StarryOS: 首次运行前准备 rootfs
cargo xtask starry rootfs --arch aarch64
cargo xtask starry qemu --arch aarch64

# Axvisor: 运行 Hypervisor QEMU 场景
cargo xtask axvisor qemu --arch aarch64
```

如果只想先跑通一个最短路径，建议从 ArceOS Hello World 开始。更多系统、架构组合和 QEMU 参数说明见 [快速开始总览](https://rcore-os.cn/tgoskits/docs/quickstart/overview) 和 [命令索引](https://rcore-os.cn/tgoskits/docs/build/commands)。

## 4. 贡献

欢迎通过 Issue 和 Pull Request 参与 TGOSKits，贡献时请遵循以下规则：

1. 范围明确的小 Bug 修复可以直接提 PR。暂不修复时只提 Issue 即可。较大修复和新增功能先在 Issue 中讨论，方案确定后再实现并提交 PR。
2. 基于 `dev` 开发。
3. PR 正文包含“当前问题、修改方案、测试验证”。缺陷修复还应写清触发条件、影响和复现或回归证据。
4. 按改动范围完成必要验证，在 PR 中记录实际结果和未验证范围。

报告问题、准备改动和跟进 PR 审查的步骤见[贡献指南](./docs/community/contributing.md)。

## 5. 许可证

TGOSKits 仓库整体采用 [Apache-2.0](./LICENSE) 许可证。部分 subtree 组件可能包含自己的许可证文件；如有差异，以组件目录中的许可证文件为准。
