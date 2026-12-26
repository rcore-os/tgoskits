---
sidebar_position: 1
sidebar_label: "概述"
---

# axbuild 概述

`scripts/axbuild` 是 TGOSKits 的统一构建、运行和测试引擎。用户通过 `cargo xtask` 选择 ArceOS、StarryOS 或 Axvisor，axbuild 负责解析请求、装配 Cargo/ostool 配置、准备镜像和测试资产，再调用 ostool 执行 Cargo、QEMU、U-Boot 或远程板卡流程。

可以把 axbuild 理解成命令和底层工具之间的调度器：它把用户通过 `cargo xtask` 做出的选择整理成 Cargo 和 ostool 能理解的参数，再启动编译、QEMU、U-Boot 或板卡流程。第一次上手可以先分清“构建配置决定编译什么”和“运行配置决定怎样启动”。

它不是简单的 shell 命令集合。axbuild 把“构建什么、启用哪些能力、如何启动、如何验证”交给不同配置分别描述，因此命令行、板卡配置和测试用例可以复用同一执行路径：同一个应用可以换目标重新构建，同一次编译结果也可以换一种方式运行。

## 1. 命令执行链

从 `cargo xtask` 到运行器的边界决定了配置由谁消费：`tg-xtask` 只转发 CLI，`AppContext` 解析请求，而各系统模块把已解析的请求交给 ostool。下图展示这个依赖方向，便于定位参数是在解析、构建还是运行阶段生效。

```mermaid
flowchart LR
    CLI["cargo xtask <command>"] --> XTASK["tg-xtask"]
    XTASK --> PARSE["axbuild::run<br/>clap 解析"]
    PARSE --> CONTEXT["AppContext + ResolvedRequest"]
    CONTEXT --> SYSTEM{"系统或工具"}
    SYSTEM --> ARCEOS["ArceOS"]
    SYSTEM --> STARRY["StarryOS"]
    SYSTEM --> AXVISOR["Axvisor"]
    SYSTEM --> TOOLS["test / ktest / clippy / image / board / axbt"]
    ARCEOS --> OSTOOL["ostool"]
    STARRY --> OSTOOL
    AXVISOR --> OSTOOL
    OSTOOL --> RUNTIME["Cargo / QEMU / U-Boot / 远程板卡"]
```

以 RISC-V 上的 ArceOS Hello World 为例，完成[环境准备](../quickstart/overview.md)后，在仓库根目录执行：

```bash
cargo xtask arceos qemu --target riscv64gc-unknown-none-elf
```

成功时，QEMU 串口会打印 `Hello, world!`，示例随后结束并返回终端。这条命令依次经过以下步骤：

1. Cargo 根据 `.cargo/config.toml` 的 `xtask` 别名启动 `tg-xtask`；
2. `tg-xtask` 转发到 `axbuild::run()`，由 axbuild 解析参数；`--target` 为该目标选择内置的 Hello World 预设；
3. axbuild 确定应用、目标和启用的特性，准备 Cargo 构建配置并编译出可执行文件；
4. axbuild 读取该目标的 QEMU 运行配置并调用 ostool 启动 QEMU。

`xtask/src/main.rs` 只负责进入 `axbuild::run()` 并映射退出状态。clap 命令定义和入口分派位于 `scripts/axbuild/src/cli/mod.rs`，三套系统的执行入口分别位于 `arceos/mod.rs`、`starry/mod.rs` 和 `axvisor/mod.rs`。

## 2. 配置职责

### 2.1 构建能力

共享宿主库 `ax-config` 的 `CommonConfig` 拥有 target、features、log、max_cpu_num、env、rustflags 和 runtime。各 OS 组合 package、ITS 或 VM 等专属字段；Rust 静态预设可直接使用，也可由稀疏用户 TOML 覆盖，但 QEMU machine、CPU、firmware 和设备不属于编译配置。

### 2.2 启动语义

选中的 `qemu-*.toml` 定义 arch 相关参数、CPU flags、firmware、UEFI 和 ELF/BIN 启动格式。`execution/qemu/boot.rs` 只追加 `--smp` 和 timeout 缩放等显式运行控制，不负责选择 QEMU 机器、CPU 或固件；rootfs drive 路径与写入策略由系统运行层通过 `rootfs/qemu` 补丁处理。

### 2.3 特性所有权

这里的“特性所有权”是指：一个 Cargo feature 由哪个软件包声明、由谁校验，最后交给谁启用。

axbuild 的 `validate_features()` 负责检查 feature 名称，`into_prepared_base_cargo_config_with_metadata()` 再根据应用与 `ax-std` 的 Cargo metadata，把能力交给真正声明它的包。

不同能力的启用方式不一样：多核支持（SMP）可由 `max_cpu_num > 1` 等规则自动推导；驱动、文件系统等能力通常需要在预设或 `features` 中显式选择，预设只是替用户预先列好一组配置。Axvisor 的 x86 虚拟化后端由运行时 CPUID 选择，不使用同名 Cargo feature。

### 2.4 构建产物

共享 Cargo 配置默认以 `to_bin = false` 创建 ELF，因此普通 `build` 默认只生成 ELF。

ArceOS 的 Build Config 可以在根级显式设置 `to_bin = true`。axbuild 会把这项请求交给 ostool，使构建在保留 ELF 的同时额外生成 raw BIN。QEMU、U-Boot 和板卡运行器再根据自身运行配置决定启动时使用 ELF 还是准备 BIN。

### 2.5 请求复用

`tmp/axbuild/.{arceos,starry,axvisor}.toml` 保存最近使用的 arch、target、config 和运行路径。`context/resolve.rs` 将 CLI 选择器、配置选择器和 Snapshot 按请求类型合并，并在 arch/target 切换时重新解析对应映射。

完整规则见 [参数与配置](./configuration)。

## 3. 源码分层

源码目录按“请求解析、构建装配、系统流程、通用运行基础设施”分层。修改问题时，应先找负责这类行为的模块，而不是在调用方重复补丁。

```text
scripts/axbuild/src/
├── lib.rs                 # 模块声明与公开入口转发
├── cli/                   # CLI 类型、clap 命令定义与分派
├── context/               # arch/target、workspace、Snapshot、请求解析
├── build/                 # 输入装配、feature 验证、Cargo std/bare target/linker
├── arceos/                # app/C app 构建、运行与测试
├── starry/                # 内核、rootfs、app、perf、kmod 与测试
├── axvisor/               # hypervisor、VM 配置、rootfs 与测试
├── test/                  # 三系统共享的测试用例与资产构建设施
├── execution/             # 通用执行层，例如 QEMU 启动控制 execution/qemu/boot.rs
├── rootfs/                # rootfs 注入、扩容、QEMU drive 补丁
├── image/                 # 镜像注册表、下载、校验与本地存储
├── checks/                # clippy、同步 lint、CI 检查
├── tools/                 # board.rs 板卡管理、axbt.rs 生成 AXBT map
└── support/               # 进程、下载、Git、日志等通用支持
```

其中：

- `context/resolve.rs` 是 CLI、Snapshot 和配置选择器的合并入口。
- `build/config_source.rs` 负责确定配置来源并只解析一次；`build/info.rs` 使用 `CommonConfig` 中的公共字段生成 Cargo 配置。
- `build/std_build.rs` 准备 musl PIE JSON target、交叉 C 环境、占位库和 linker wrapper。
- `execution/qemu/boot.rs` 只追加 `--smp`、timeout 缩放等显式运行控制。
- `rootfs/qemu` 处理 QEMU rootfs drive 选择与 `RootfsWritePolicy` 写入策略。
- `image/storage.rs` 是 managed rootfs 的统一存储和拉取入口。

固件路径由镜像存储、QEMU TOML 或具体设备流程提供；`scripts/axbuild/src/` 中的运行模块只消费这些已解析的路径。

## 4. 系统职责

三套系统复用请求和工具链基础设施，但各自拥有不同的构建单元和运行资产。下表用于识别应进入哪个系统模块维护特定行为。

| 系统 | 构建单元 | 默认架构 | 专属配置 | 运行资产 |
| --- | --- | --- | --- | --- |
| ArceOS | 一个 workspace app；也支持 `app-c` | aarch64 | `package`、可选 `app-c` | 默认 QEMU 使用新建 FAT32 镜像 |
| StarryOS | `starryos` 内核 | riscv64 | board target、可选 `.its` | managed Alpine rootfs、AXBT map、可选 uImage |
| Axvisor | `axvisor` 内核 + VM 配置列表（可以为空）| aarch64 | `vm_configs`、x86 `vmx`/`svm` | managed/VM 推导 rootfs、guest 镜像和 firmware |

三者共享命令风格和底层基础设施，但各系统的子命令、参数与配置结构由各自模块定义；使用时应以 `cargo xtask <系统> --help` 和对应系统的文档为准，不能把某一系统的参数直接套到另一系统。
