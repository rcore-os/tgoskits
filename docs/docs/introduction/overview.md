---
sidebar_position: 1
sidebar_label: "概览"
---
# 项目概览

TGOSKits 是面向操作系统与虚拟化研发的 Rust 集成工作区。仓库维护 **ArceOS**、**Starry** 和 **Axvisor**，以及可在不同系统中组合的文件系统、网络栈、内存管理、驱动、平台和虚拟化组件。应用示例、系统测试和性能基准随源码维护，主要通过 `cargo xtask` 和 `axbuild` 构建与运行。

:::tip 快速开始

在支持项目技能的智能体中打开 TGOSKits 仓库，发送 `$studio 运行 Starry`。在浏览器所在电脑的终端执行返回的一行命令，从总览打开运行中的实验。看到 Shell 提示符后点击「接管输入」即可操作。[复制提示词或终端命令](/agent)

:::

## 1. 项目定位

TGOSKits 的边界不是单一操作系统发行版，而是系统软件组件的开发、组合和跨系统验证环境。项目将可以独立演进的 crate 与完整系统放入同一 workspace，使底层能力可以在多个系统中复用，同时保留各系统独立的产品边界。

### 1.1 系统范围

仓库覆盖模块化内核、Linux 兼容内核和 Type-I Hypervisor 三类运行环境。内核源码位于 `kernels/`，正式入口和板卡资料位于 `platforms/axplat-dyn/`，应用和运行场景位于 `apps/`，系统级回归用例位于 `tests/system/`。

| 系统                     | 定位                              | 系统源码         | 应用与场景        | 系统测试                |
| ------------------------ | --------------------------------- | ---------------- | ----------------- | ----------------------- |
| [ArceOS](./arceos.md)     | 可组合的模块化操作系统            | `kernels/arceos/`   | `apps/arceos/`  | `tests/system/arceos/`   |
| [Starry](./starry.md) | 面向 Linux 应用兼容的多进程系统   | `kernels/starry/` | `apps/starry/`  | `tests/system/starry/` |
| [Axvisor](./axvisor.md)   | 支持多 Guest 的 Type-I Hypervisor | `kernels/axvisor/`  | `apps/axvisor/` | `tests/system/axvisor/`  |

### 1.2 工作区模型

根 `Cargo.toml` 的 `workspace.members` 声明参与统一构建的 Rust 软件包，`workspace.dependencies` 记录共享依赖和本地组件路径。组件、平台和内核在同一仓库中维护。

| 领域     | 目录                | 主要职责                                                                                                                              |
| -------- | ------------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| 通用组件 | `components/`     | `ax-task`、`ax-sched` 等任务调度组件，以及同步、CPU 抽象和中断框架                                                                |
| 文件系统 | `components/fs/`             | `ax-fs-ng` 负责文件系统与挂载，`axfs-ng-vfs` 定义 VFS 接口，`ax-block` 提供块 I/O，`axfs-backends` 和 `rsext4` 提供后端实现 |
| 网络     | `components/net/`            | `ax-net` 管理网络接口、协议栈和套接字                                                                                               |
| 内存     | `components/memory/`         | 分配器、地址类型、页表、地址空间、DMA 与 MMIO API                                                                                     |
| 驱动     | `drivers/`        | `ax-driver` 组织设备发现，`drivers/interface/` 定义设备接口，各设备目录提供驱动实现                                               |
| 虚拟化   | `components/virtualization/` | VM、vCPU、地址空间、虚拟中断控制器和虚拟设备                                                                                          |
| 平台     | `platforms/`      | `someboot`、`somehal` 和 `axplat-dyn` 等组件负责启动交接、平台发现和硬件抽象                                                    |

文件系统通过块设备接口使用 `drivers/blk/` 的设备驱动。对应地，`components/net/ax-net` 负责网络通信，`drivers/net/` 提供网卡等网络设备的驱动。共用的目标平台、开发环境、启动流程和完整目录树见[项目架构](./project.md)。

### 1.3 入门路径

第一次接触操作系统开发，可以先在 QEMU 中启动一个系统，再按要解决的问题学习操作系统概念。阅读 Rust 源码时，先认识 crate（Rust 的编译单元）、Cargo workspace（统一管理多个软件包的工作区）和 feature（可选的编译能力），就能从根 `Cargo.toml` 找到示例应用及其依赖。

| 学习目标                | 建议顺序                                                                                                                                                                        |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 启动并修改第一个示例    | [环境准备](../quickstart/overview) → [ArceOS Hello World](../quickstart/arceos) → 修改 `apps/arceos/helloworld`。先看懂内核如何启动应用，虚拟化可以等到需要运行客户机时再学。 |
| 理解 Linux 应用如何运行 | [Starry 快速上手](../quickstart/starry) → 地址空间与用户态/内核态 → 进程、调度与系统调用 → [Starry 内核架构](../architecture/starry/overview.md)。                     |
| 运行客户机并理解虚拟化  | [Axvisor 快速上手](../quickstart/axvisor) → 虚拟机、虚拟 CPU 与中断基础 → [Axvisor 架构](../architecture/axvisor/overview.md)。先用预设启动客户机，再查看虚拟设备与内存配置。   |

## 2. 构建与配置

三套系统共享 `tools/axbuild` 提供的配置解析和运行编排。各 OS 的 Rust 预设保存 target、feature、CPU 上限及自身资源策略，用户 TOML 可以稀疏覆盖或完全自定义；`build`、`qemu`、`uboot` 和 `board` 消费同一解析结果，不生成临时配置文件。只有显式 `defconfig` 才导出可编辑 TOML。

### 2.1 配置模型

完成[环境准备](../quickstart/overview.md)后，从 TGOSKits 仓库根目录执行本节命令。每套系统在 `tools/axbuild/src/<os>/config/presets/` 中维护命名预设，由 `config ls` 枚举。ArceOS 配置还要选择应用包，Starry 配置可以显式关联 ITS，Axvisor 配置可以关联 `platforms/axplat-dyn/boards/<board>/axvisor/guests/` 下的客户机配置。

| 阶段     | 输入或产物                            | 实现入口                                |
| -------- | ------------------------------------- | --------------------------------------- |
| 配置发现 | Rust 静态 registry                    | `cargo arceos config ls`              |
| 默认配置 | 选中的板卡名                          | `cargo arceos defconfig qemu-riscv64` |
| 构建解析 | target、feature、SMP、VM 配置         | `tools/axbuild/`                    |
| 应用构建 | ArceOS Hello World 的 ELF | `cargo arceos build --package arceos-helloworld --arch riscv64` |
| 运行后端 | QEMU、U-Boot、远程板卡                | `qemu`、`uboot`、`board` 子命令   |

### 2.2 命令入口

`tools/xtask/` 中的 `tg-xtask` 统一提供宿主命令入口，`tools/axbuild/` 中的 `axbuild` 负责配置解析、构建和运行编排。

| 命令入口               | 功能                                              | 典型用法                                  |
| ---------------------- | ------------------------------------------------- | ----------------------------------------- |
| `cargo xtask test`   | 主机端标准库单元测试（`std_crates.csv` 白名单） | `cargo xtask test`                      |
| `cargo xtask clippy` | Clippy 静态检查（支持全量、指定包和增量模式）     | `cargo xtask clippy --since origin/dev` |
| `cargo arceos`       | ArceOS 配置、构建与运行                           | `cargo arceos defconfig qemu-riscv64`   |
| `cargo starry`       | Starry 配置、构建、运行与测试                   | `cargo starry defconfig qemu-aarch64`   |
| `cargo axvisor`      | Axvisor 配置、构建、运行与测试                    | `cargo axvisor defconfig qemu-aarch64`  |
| `cargo xtask board`  | 远程开发板管理                                    | `cargo xtask board ls`                  |

快捷命令由根目录 `.cargo/config.toml` 映射到 `cargo xtask`。`clippy --since origin/dev` 按相对该 Git 引用的已提交差异选择软件包。`board ls` 使用已配置的 ostool-server 查询板卡，连接参数也可以通过 `--server` 和 `--port` 提供。

## 3. 验证体系

验证按运行边界分为 Host、QEMU 和物理板卡三个层级。Host 层检查可在标准库环境运行的 crate 与静态规则，QEMU 层验证完整系统镜像，板卡层覆盖固件交接、真实中断控制器、DMA 和设备驱动。

| 层级  | 主要入口                                                       | 覆盖范围                             | 外部依赖                             |
| ----- | -------------------------------------------------------------- | ------------------------------------ | ------------------------------------ |
| Host  | `cargo xtask test`、`cargo xtask clippy`                   | 白名单 crate、格式、静态检查         | Rust 工具链                          |
| QEMU  | `cargo starry test qemu --target riscv64gc-unknown-none-elf` | 启动、系统调用、设备模型、Guest 运行 | QEMU、rootfs 或 Guest 镜像           |
| Board | `cargo starry test board --board orangepi-5-plus --test-case native-hardware-smoke` | 固件、板级平台和真实设备 | 可访问的板卡服务器、已登记的板卡和串口 |

可以先用 `cargo starry test board --list` 查看板测用例。实际运行时按所选板卡和用例准备运行资产，并配置可访问的板卡服务器。`tests/system/arceos/` 维护 Rust、C、CPU 和驱动用例，`tests/system/starry/` 按 QEMU 与板卡组织 Linux 兼容性场景，`tests/system/axvisor/` 验证虚拟机启动及运行行为。

`nixos-tests/starry/cases/` 保存 NixOS 集成用例，由 `apps/starry/nixos/` 的应用入口选中。性能基准使用 `tests/benchmarks/starry/` 和 `tests/benchmarks/axvisor/` 中的负载与配置，持续集成从 `scripts/jenkins/checks/benchmarks/` 选择和调度这些检查。 [StarryOS NixOS 集成测试](../architecture/starry/nixos-stage2.md)
