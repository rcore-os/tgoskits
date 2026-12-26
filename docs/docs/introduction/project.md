---
sidebar_position: 2
sidebar_label: "项目架构"
---

# 项目架构

ArceOS、StarryOS 和 Axvisor 共用一个 Cargo 工作区，在同一套工具链下组合文件系统、网络、驱动和虚拟化组件。项目通过 `cargo xtask` 统一提供构建、运行和测试入口。

## 1. 架构与平台 {#platforms}

三套系统都提供 AArch64、RISC-V 64、x86_64 和 LoongArch64 的 QEMU 预设。目标规格规定可用指令和调用约定，系统预设选择需要编入镜像的能力。各系统的启动方式与开发板支持见 [ArceOS](./arceos.md)、[StarryOS](./starryos.md) 和 [Axvisor](./axvisor.md)。

### 1.1 裸机目标

裸机目标规格集中在 `scripts/targets/bare/`。其中的浮点 ABI 决定浮点参数和返回值如何传递，目标特性决定编译器默认可以使用哪些指令。

| 架构 | 裸机逻辑目标 | 浮点 ABI 与默认指令集 |
| --- | --- | --- |
| AArch64 | `aarch64-unknown-none-softfloat` | 软浮点，默认禁用 NEON |
| RISC-V 64 | `riscv64gc-unknown-none-elf` | 硬浮点 `LP64D`，启用单精度 `F` 和双精度 `D` 扩展 |
| x86_64 | `x86_64-unknown-none` | 软浮点，默认禁用 SSE、AVX 等扩展 |
| LoongArch64 | `loongarch64-unknown-none-softfloat` | 软浮点 `LP64S`，默认禁用 `F` 和 `D` 扩展 |

RISC-V 沿用 `riscv64gc` 的硬浮点基线。AArch64 和 LoongArch64 的裸机构建采用软浮点目标，便于内核集中管理任务的浮点寄存器状态。使用 Rust 标准库的构建采用独立的 musl 目标。 [Rust 裸机目标](https://doc.rust-lang.org/rustc/platform-support.html) · [构建目标映射](../build/configuration.md)

### 1.2 平台与设备

静态平台在编译时选定板卡，动态平台则在启动时从 FDT（扁平设备树）或 ACPI 表获取硬件描述。平台层负责固件交接，并向系统提供内存、中断和控制台等能力。网卡、磁盘等设备由 `drivers/` 中的具体驱动接入。 [动态平台](../architecture/platform/dynamic.md) · [驱动体系](../architecture/driver/overview.md)

## 2. 工程基线

根 `Cargo.toml` 管理工作区的共用依赖、版本和构建配置。各系统在这个基线上通过预设选择目标与功能组合。

| 属性 | 值 |
| --- | --- |
| 组织 | `rcore-os/tgoskits` |
| 工作区版本 | `0.5.16` |
| 许可证 | Apache-2.0 |
| Rust Edition | 2024，依赖解析器版本 3 |
| Release 构建 | 启用 `lto = "fat"` |

## 3. 开发环境 {#development-environment}

推荐在 x86_64 Linux 上开发，例如 Ubuntu 22.04 或 Debian 12 及以上版本。首次运行可以使用预构建容器，已有本地工具链时也可以在宿主机开发。 [环境准备](../quickstart/overview.md)

### 3.1 宿主工具

`rust-toolchain.toml` 固定使用 `nightly-2026-11-13` 的 `minimal` profile，声明 `rust-src`、`llvm-tools`、`rustfmt` 和 `clippy`。运行镜像使用对应架构的 QEMU，C 应用和测试资产按需使用 musl 交叉编译器以及 `make`、`cmake` 或 `ninja-build`。`cargo-binutils` 用于检查产物，`ostool` 作为 Cargo 依赖提供镜像处理、QEMU 和 U-Boot 启动支持。

### 3.2 容器镜像

标准镜像基于 Ubuntu 24.04，内置 QEMU 11.1.1、四种架构的 musl 交叉工具链和仓库指定的 Rust 工具链，工作目录为 `/workspace`。`container/Dockerfile` 定义标准镜像，`container/Dockerfile.axvisor-lvz` 提供 Axvisor 在 LoongArch64 上运行客户机所需的 LVZ 扩展。 [容器发布说明](../ci/publishing/containers.md)

## 4. 核心架构

三套系统共用运行时基础设施。系统能力通过平台接口使用硬件资源，设备驱动与共享组件则为不同系统提供可复用的实现。

### 4.1 运行时依赖

图中箭头从使用方指向提供方。系统能力既能复用文件系统和网络等组件，也能通过平台层访问设备。

```mermaid
flowchart TD
  systems["系统入口"] --> services["系统能力"]
  services --> platform["平台与硬件抽象"]
  services --> shared["共享组件"]
  platform --> drivers["设备驱动实现"]
  platform --> shared
  drivers --> shared
```

下表按运行时职责对应源码目录。例如 `drivers/interface/` 定义设备接口，`drivers/blk/` 提供具体块设备驱动。

| 层次 | 代表目录 | 职责 |
| --- | --- | --- |
| 系统入口 | `apps/arceos/`、`platforms/examples/axplat-dyn/starryos/`、`kernels/axvisor/` | 启动 ArceOS 应用、StarryOS 用户态或 Axvisor 管理程序 |
| 系统能力 | `kernels/arceos/modules/`、`kernels/starryos/kernel/`、`kernels/axvisor/src/` | 运行时、调度、系统调用与虚拟机管理 |
| 平台与硬件抽象 | `platforms/`、`components/ax-cpu/` | 固件交接、CPU 与平台适配 |
| 设备驱动实现 | `drivers/blk/`、`drivers/net/`、`drivers/intc/` 等 | 控制实体或模拟设备 |
| 共享组件 | `components/`、`fs/`、`memory/`、`net/`、`virtualization/`、`drivers/interface/` | 提供共享实现与设备接口 |

### 4.2 启动顺序

在动态平台上，固件加载镜像后，平台层先建立早期运行环境，再把控制权交给系统运行时。运行时初始化内存、调度和设备，随后进入各系统的启动入口。

```mermaid
flowchart LR
  firmware["固件加载镜像"] --> platform["平台接收启动资源"]
  platform --> runtime["初始化运行时与设备"]
  runtime --> smp["启用多核时启动次核"]
  smp --> system["进入系统入口"]
```

进入系统入口后，ArceOS 运行应用，StarryOS 从根文件系统启动首个用户进程，Axvisor 启动虚拟机管理程序。 [动态平台启动设计](../architecture/platform/dynamic.md)

## 5. 仓库结构

系统实现集中在 `os/`，文件系统、内存和网络等共享能力各有独立目录。应用场景、系统回归和性能基准分别放在 `apps/`、`test-suit/` 和 `benchmarks/`。

```text
tgoskits/
├── apps/                      # 可运行应用、客户机示例与手动场景
│   ├── arceos/
│   ├── starry/
│   ├── axvisor/
│   └── suite/
├── benchmarks/                # StarryOS 与 Axvisor 性能用例
├── bootloader/                # 引导程序（axloader）
├── components/                # 调度、同步、CPU 抽象和中断等通用组件
├── container/                 # CI 与开发容器
├── docs/                      # 文档站点、设计文档和社区资料
├── drivers/                   # 驱动核心、设备接口和具体实现
├── fs/                        # 文件系统、VFS、块 I/O 与存储后端
├── memory/                    # 分配器、页表、地址空间、DMA 与 MMIO API
├── net/                       # ax-net 网络栈
├── nixos-tests/               # StarryOS 上的 NixOS 集成测试
├── os/
│   ├── arceos/
│   ├── StarryOS/
│   └── axvisor/
├── platforms/                 # 启动、固件交接与平台适配
├── scripts/                   # 构建编排、目标规格与仓库维护
├── test-suit/                 # 三套系统的系统级回归测试
├── tools/                     # qperf 等开发工具
├── virtualization/            # VM、vCPU、虚拟中断控制器与虚拟设备
└── xtask/                     # 工作区命令入口
```

测试套件的英文为 *test suite*，仓库路径使用 `test-suit/`。各类用例的执行入口见[项目概览](./overview.md)和[性能基准验证](../ci/testing/benchmarks.md)。
