<h1 align="center">AxVisor</h1>

<p align="center">一个统一组件化的 Type I 类型的虚拟机管理程序</p>

<div align="center">

[![GitHub stars](https://img.shields.io/github/stars/arceos-hypervisor/axvisor?logo=github)](https://github.com/arceos-hypervisor/axvisor/stargazers)
[![GitHub forks](https://img.shields.io/github/forks/arceos-hypervisor/axvisor?logo=github)](https://github.com/arceos-hypervisor/axvisor/network)
[![license](https://img.shields.io/github/license/arceos-hypervisor/axvisor)](https://github.com/arceos-hypervisor/axvisor/blob/master/LICENSE)

</div>

[English](README.md) | 中文

# 简介

Axvisor 是组件化的第一类虚拟机管理程序。平台工程依赖 `axvisor` 内核库，复用 `ax-runtime` 提供的任务、内存和文件系统服务。官方动态平台从[可执行程序入口](../../platforms/axplat-dyn/bin/axvisor/src/main.rs)启动宿主，随后进入[客户机管理流程](src/run.rs)。

官方实现支持 x86_64、AArch64、RISC-V 和 LoongArch。自定义平台可以使用 [GuestBackend](src/backend/mod.rs) 接入自己的虚拟化后端。板卡和客户机配置见[动态平台](../../platforms/axplat-dyn/README.md)。

## 架构

AxVisor 的软件架构分为如下图所示的五层，其中，每一个框都是一个独立的组件，组件之间通过标准接口进行通信。完整的架构描述可以在[文档](https://arceos-hypervisor.github.io/axvisorbook/docs/overview)中找到。

![Architecture](https://arceos-hypervisor.github.io/doc/assets/arceos-hypervisor-architecture.png)

## 硬件平台

AxVisor 已在多种硬件平台上完成验证，涵盖从虚拟化环境到实际物理设备的广泛支持。为方便用户快速部署，我们在 [axvisor-guest](https://github.com/arceos-hypervisor/axvisor-guest) 仓库中提供了各平台的一键构建脚本，可自动生成对应的镜像文件。

| 平台名称 | 架构支持 | 主要特点 |
|---------|---------|---------|
| QEMU | ARM64, x86_64 | 虚拟化平台，支持多架构，用于开发和测试 |
| Orange Pi 5 Plus | ARM64 | 基于 Rockchip RK3588 的开发板，高性能 ARM 平台 |
| 飞腾派 | ARM64 | 基于飞腾 E2000Q 处理器的开发板，国产 ARM 平台 |
| ROC-RK3568-PC | ARM64 | 基于 Rockchip RK3568 的开发板，适合工业应用 |
| EVM3588 | ARM64 | 基于 Rockchip RK3588 的评估板，企业级应用 |

## 客户机系统

AxVisor 支持多种操作系统作为客户机运行，从轻量级微内核到成熟的宏内核系统均有良好兼容性。为简化用户部署流程，我们在 [axvisor-guest](https://github.com/arceos-hypervisor/axvisor-guest) 仓库中提供了针对不同客户机系统的一键构建脚本，可快速生成适配的客户机镜像。

| 客户机系统 | 系统类型 | 架构支持 | 特点描述 |
|-----------|---------|---------|---------|
| [ArceOS](https://github.com/arceos-org/arceos) | Unikernel | ARM64, x86_64, RISC-V | 基于Rust的组件化操作系统，轻量级、高性能 |
| [Starry-OS](https://github.com/Starry-OS) | 宏内核操作系统 | ARM64, x86_64 | 面向嵌入式场景的实时操作系统 |
| Linux | 宏内核操作系统 | ARM64, x86_64, RISC-V | 成熟稳定的通用操作系统，丰富的软件生态 |

# 构建

AxVisor 基于 Rust 生态系统构建，通过扩展的 xtask 工具链提供了完整的项目构建、配置管理和调试支持，为开发者提供统一且高效的开发体验。

## 构建环境

> **快速开始**：在工作区根目录运行 `cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/general/shell-and-block`。

首先，在 Linux 环境下，需要安装 `libssl-dev gcc libudev-dev pkg-config` 等基本开发工具包。

其次，AxVisor 是使用 Rust 编程语言编写的，因此，需要根据 Rust 官方网站的说明安装 Rust 开发环境，并使用 `cargo install cargo-binutils` 命令安装 [cargo-binutils](https://github.com/rust-embedded/cargo-binutils) 以便使用 `rust-objcopy` 和 `rust-objdump` 等工具

> 根据需要，可能还要安装 [musl-gcc](http://musl.cc/x86_64-linux-musl-cross.tgz) 来构建客户机应用程序

## 配置文件

AxVisor 分别使用构建预设、宿主运行配置和客户机配置选择编译目标、宿主启动方式与客户机资源。

### 宿主配置

`tools/axbuild/src/axvisor/config/presets/` 中的预设描述编译目标、功能和驱动。默认 QEMU 运行配置位于 `platforms/axplat-dyn/boards/qemu-<arch>/axvisor/`，用于配置模拟器、固件和宿主运行设备。

> 客户机配置项 `vm_configs` 默认并没有指定，在实际使用时需要进行指定!

### 客户机配置

客户机配置定义基本信息、内核配置、内存区域和设备。

QEMU 客户机配置位于 `platforms/axplat-dyn/boards/qemu-<arch>/axvisor/guests/`，实体板卡的客户机配置位于 `platforms/axplat-dyn/boards/<board>/axvisor/guests/`。文件名保留客户机系统和变体，例如 `arceos-smp1.toml` 或 `linux-smp1.toml`。

## 管理 Shell 语法

AxVisor 管理 Shell 使用 `shlex` 的 POSIX 风格规则拆分命令行。单双引号可以组合参数，反斜杠按 `shlex` 规则转义，`""` 或 `''` 会产生空参数。未闭合引号和末尾孤立反斜杠属于语法错误。只有 ASCII shell 空白字符用于分隔参数。

分词不提供变量展开、glob、管道、通用重定向或 job control。命令查找、选项校验和 handler 行为仍由 AxVisor 自身实现。

串口管理 Shell 的 `shell::console_init` 支持方向键浏览历史和移动光标、Delete 删除光标处字符、Home/End 或 Ctrl+A/E 移到行首/行尾。Ctrl+W 删除前一个词，Ctrl+U 清空当前行，Ctrl+K 删除光标到行尾，Ctrl+C 取消尚未执行的输入。SGR 鼠标报告等未支持的 CSI 序列会完整消费，不会混入命令。

串口管理 Shell 的 `history` 内建命令由 `handle_builtin_commands` 分派，并操作 `CommandHistory` 保存的当前会话记录。列表按保留窗口从 1 开始编号，并显示 `history` 自身；`history -c` 清空包括自身在内的全部记录，之后方向键不会带回旧命令。`history -N` 显示最后 N 条，N 为正十进制整数，计数包含当前命令自身，输出沿用完整历史中的原始编号。

`history | grep PATTERN` 对命令文本做区分大小写的字面子串匹配（不是正则），PATTERN 必须恰好一个；`history -N | grep PATTERN` 先取最后 N 条再过滤。只接受单个 `grep PATTERN` 过滤阶段，其他管道组合、grep 选项和多余参数都会报错且不会清空已有记录；非法命令自身仍按既有规则加入历史。历史仅存在于当前串口管理 Shell 会话，不持久化；浏览器 network shell 不保留历史，执行 `history` 会明确提示不可用。

Tab 通过 `shell::completion::complete_line` 补全命令和子命令；启用文件系统支持时还补全路径。唯一候选会补齐，目录追加 `/`；多个候选先补公共前缀，再按 Tab 列出候选。补全只在词尾处理未加引号、未转义的输入，文件名限 ASCII 字母、数字、`_`、`-` 和 `.`。这些按键针对串口管理 Shell；客户机控制台仍由客户机处理输入，Ctrl+X 后按 h 返回管理 Shell。

使用 QEMU `-nographic` 时，连续按两次 Ctrl+A 才会向管理 Shell 发送一个 Ctrl+A；Ctrl+A 后按 x 由 QEMU 自身处理并退出模拟器。维护中的 Linux smoke 镜像以 `sh` 作为 PID 1，关机使用 `poweroff -f`；AxVisor 收到 PSCI 关机请求后停止客户机并返回管理 Shell，再执行 `exit` 关闭宿主。

## 编译

AxVisor 使用 xtask 工具进行构建管理，支持多种硬件平台和配置选项。快速构建及运行 AxVisor，请参见配置套文档中的[快速上手](https://arceos-hypervisor.github.io/axvisorbook/docs/quickstart)章节。

`axvisor` 软件包提供内核库。官方动态平台由 `axplat-dyn-axvisor` 软件包装配，产物名为 `axvisor`。该装配以 `net` 功能启用宿主网络，以 `web` 功能启用网页管理接口。在构建配置中设置 `no_default_features = true` 可关闭默认的宿主网络，同时保留本地文件系统加载客户机和串口管理。

仓库外平台可启用 `runtime`，通过 `axvisor::platform` 导出板级实现 `Machine`，再调用 `axvisor::Kernel::<Machine>::new(boot).run(application)` 初始化宿主。启用 `std-compat` 时，`.run_rust_main()` 会在标准库初始化后进入最终镜像的 Rust `main`；启用 `smp` 时，次核把自己的凭证交给 `axvisor::Kernel::<Machine>::start_secondary(boot)`。应用创建自己的 `axvisor::backend::GuestBackend` 并调用 `boot_guests`，复用归档根切换、客户机目录索引和 `axvisor.vm_start` / `axvisor.vm_prepare` 参数验证。后端负责创建和运行客户机、处理生命周期请求，并提供状态快照。官方动态平台通过 `axvm` 功能启用内置后端及其串口和网页管理接口。

1. **查看内置预设**：使用 `cargo xtask axvisor config ls` 查看 Rust 静态配方的名称、板卡和 target，`config show --preset <name>` 展示解析结果。

2. **按需导出**：使用 `cargo xtask axvisor defconfig <name>` 原子导出展开 TOML 到 `tmp/axbuild/config/axvisor/build-<target>.toml`，写出成功后更新选择；这不是构建前置步骤。

3. **执行构建**：使用 `cargo xtask axvisor build --preset <name>` 直接构建；`--preset <name> --config local.toml` 应用稀疏覆盖，`--config full.toml` 可提供完全自定义输入。普通构建不隐式生成配置文件。

4. **运行 QEMU**：在工作区根目录使用 `cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/general/shell-and-block` 运行维护中的 smoke 用例。

# 贡献

欢迎 fork 本仓库并提交 pull request。这个项目的存在与发展得益于所有贡献者的支持。

<a href="https://github.com/arceos-hypervisor/axvisor/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=arceos-hypervisor/axvisor" />
</a>

您也可以扫描下方二维码加入讨论群（请务必发送备注信息：AxVisor），进行问题咨询、经验交流与反馈建议。

![group](https://arceos-hypervisor.github.io/axvisorbook/assets/images/group-c0e9fb6c8a7720a1f7eb55d3f4f40b4c.png)

# 许可协议

AxVisor 采用 Apache License 2.0 开源协议。详见 [LICENSE](./LICENSE) 文件。
