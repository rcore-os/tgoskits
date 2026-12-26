---
sidebar_position: 3
sidebar_label: "ArceOS"
---

# ArceOS 简介

ArceOS 是一个模块化 Unikernel。应用与所需内核组件链接成一个镜像，适合直接运行单一应用、选配系统能力和验证底层组件。仓库中的 Hello World、Shell 和网络例子都位于 `apps/arceos/`。

## 1. 系统组成

ArceOS 的运行时、系统 API 和应用库分别由 `kernels/arceos/modules/`、`kernels/arceos/api/` 和 `kernels/arceos/ulib/` 维护。应用通过 `ax-std` 或 `ax-libc` 接入这些接口，根据 Cargo feature 选择所需能力。

### 1.1 应用与系统接口

`ax-api` 提供 Rust 系统 API，`ax-posix-api` 提供 POSIX 兼容接口。以 `apps/arceos/helloworld` 为例，`Cargo.toml` 选择应用依赖，运行时初始化完成后进入应用的 `main()`。

```mermaid
flowchart TD
    apps["apps/arceos · 应用"] --> ulib["应用库 · ax-std、ax-libc"]
    ulib --> api["系统 API · ax-api、ax-posix-api"]
    ulib --> modules["内核模块 · ax-runtime、ax-irq、ax-mm"]
    api --> modules
    api --> shared["共享组件 · ax-fs-ng、ax-net"]
    modules --> shared
```

### 1.2 运行时

`ax-runtime` 的 `rust_main()` 初始化调度、中断和设备，再进入应用入口。它按 `fs` 和 `net` feature 装配 `components/fs/ax-fs-ng` 与 `components/net/ax-net`。Starry 和 Axvisor 也使用这套运行时初始化基础。 [ArceOS 架构](../architecture/arceos/overview.md)

## 2. 架构与平台

`tools/axbuild/src/arceos/config/presets/` 提供目标和默认应用选择，`platforms/axplat-dyn/boards/qemu-<arch>/arceos/` 中的 TOML 决定模拟器参数、启动方式和运行设备。更换应用时可以用 `--package` 指定同一平台上的其他包。

### 2.1 QEMU

四种架构均有 Hello World 预设、系统级 Rust/C 测试和 `axtest` 入口。下面列出各预设使用的默认启动方式。

| 架构 | 默认预设 | QEMU 平台和启动方式 |
| --- | --- | --- |
| AArch64 | `qemu-aarch64` | `virt`，直接加载镜像 |
| RISC-V 64 | `qemu-riscv64` | `virt`，通过 QEMU 的默认固件入口启动 |
| x86_64 | `qemu-x86_64` | `q35`，UEFI |
| LoongArch64 | `qemu-loongarch64` | `virt`，UEFI |

完成[环境准备](../quickstart/overview.md)后，在仓库根目录运行 `cargo xtask arceos config ls` 可查询预设。以下两条命令在同一检出中保存 RISC-V 配置并启动示例，成功时串口打印 `Hello, world!`。

```bash
cargo xtask arceos defconfig qemu-riscv64
cargo xtask arceos qemu
```

从指定应用启动、退出模拟器和执行回归测试的命令见 [ArceOS 快速上手](../quickstart/arceos.md)和 [ArceOS 测试](../build/arceos/test.md)。

### 2.2 实体板卡

`cargo xtask arceos test board --list` 列出从 `tests/system/arceos/` 下各测试分组发现的用例。OrangePi 5 Plus 通过 `board-orangepi-5-plus/suite.toml` 声明内核态和用户态 PMU 测试批次，龙芯 3A6000 LL 则在 `board-loongson-3a6000-ll/http-boot/` 中以板卡配置验证 `axloader` 加载 ArceOS。常规板卡预设由 `config ls` 列出，运行配置位于 `platforms/axplat-dyn/bin/arceos/configs/`。 [ArceOS 测试](../build/arceos/test.md)
