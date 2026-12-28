---
sidebar_position: 4
sidebar_label: "Starry"
---

# Starry 简介

Starry 是一个以 Linux 用户态兼容为目标的多进程操作系统。它复用 ArceOS 的运行时与平台能力，由 `starry` 实现系统调用、进程、地址空间和文件等 Linux 接口，在合适的根文件系统上运行 Linux 用户态程序。

## 1. 系统组成

`platforms/axplat-dyn/bin/starry/` 提供系统启动入口，`kernels/starry/` 负责用户态兼容行为。运行应用需要为目标架构准备根文件系统及其用户态程序。

### 1.1 内核与共享组件

`kernel/src/syscall/` 分发 Linux 系统调用，`kernel/src/task/` 和 `kernel/src/namespace/` 管理进程、线程与 PID 命名空间。`starry::signal` 和 `starry::user_abi` 分别提供信号和用户地址空间实现，文件系统与网络使用共享的 `ax-fs-ng` 和 `ax-net`。

### 1.2 用户态启动

运行时建立根文件系统后，系统入口解析 `rdinit=` 或 `init=` 等启动参数，并用 `starry::boot::init_candidates()` 选择第一个用户程序。默认 QEMU 流程可使用按架构准备的 Alpine rootfs，`apps/starry/` 中的应用用例进一步验证实际用户态负载。 [Starry 架构](../architecture/starry/overview.md) · [Starry 应用命令](../build/starry/app.md)

## 2. 架构与平台

`tools/axbuild/src/starry/config/presets/` 定义目标和内核构建能力，`platforms/axplat-dyn/boards/qemu-<arch>/starry/` 与板测目录分别保存模拟和实机启动配置。系统级回归覆盖内核启动、系统调用兼容性和设备运行。

### 2.1 QEMU

四种架构均有系统测试和 OpenRC 串口用例，分别位于 `tests/system/starry/qemu/standard/system/` 与 `tests/system/starry/qemu/standard/openrc/`。默认启动预设如下。

| 架构 | 默认预设 | QEMU 平台和启动方式 |
| --- | --- | --- |
| AArch64 | `qemu-aarch64` | `virt`，直接加载镜像 |
| RISC-V 64 | `qemu-riscv64` | `virt`，通过 QEMU 的默认固件入口启动 |
| x86_64 | `qemu-x86_64` | `q35`，UEFI |
| LoongArch64 | `qemu-loongarch64` | `virt`，UEFI |

完成[环境准备](../quickstart/overview.md)后，在仓库根目录运行 `cargo xtask starry config ls` 可查询预设。以下两条命令在同一检出中选择 RISC-V 配置并启动镜像，缺少所需 rootfs 时由 `qemu` 自动准备。

```bash
cargo xtask starry defconfig qemu-riscv64
cargo xtask starry qemu
```

运行回归用例时，`cargo xtask starry test qemu --arch riscv64` 根据所选用例的 `shell_check_steps`、`fail_regex` 和超时配置判定结果。 [Starry 快速上手](../quickstart/starry.md) · [Starry 测试](../build/starry/test.md)

### 2.2 实体板卡

`cargo xtask starry test board --list` 列出从 `tests/system/starry/` 根目录递归发现的板测用例。运行配置为 `board-*.toml`，构建配置位于用例目录或上层最近的构建目录。仓库现有实机用例放在 `board/` 下，例如 `tests/system/starry/board/visionfive2/boot/`。下表列出代表性平台和 Jenkins 日常板测的启用情况。

| 开发板 | 架构或 SoC | 板测或预设 | Jenkins 日常板测 |
| --- | --- | --- | --- |
| OrangePi 5 Plus | AArch64 / RK3588 | 启动、USB、网络、PCIe、PWM 和 NPU 等 | 已注释 |
| AKA-00 SG2002 | RISC-V 64 / SG2002 | 启动、USB、无线网络与 TPU 等 | 已注释 |
| VisionFive 2 | RISC-V 64 / JH7110 | 现有根文件系统的交互 Shell 启动用例 | 已启用 |
| JL-LSGD2K10 | LoongArch64 / LS2K1000 | 启动用例，另有 U-Boot 快速上手 | 已注释 |
| LicheeRV Nano SG2002 | RISC-V 64 / SG2002 | 启动与 PWM 用例 | 仅启用启动用例 |
| BananaPi K3 | RISC-V 64 | BusyBox 启动及串口接收检查 | 已启用 |
| ROCK 4D | AArch64 / RK3576 | 可手动运行的启动用例 | 未启用 |
| K230 CanMV | RISC-V 64 / K230 | `k230-canmv` 构建预设 | 未启用 |

以 `scripts/jenkins/checks/test-suit/starryos/boards.toml` 中启用的检查为准。OrangePi 5 Plus 的跨系统机器人对照命令还涉及 `scripts/jenkins/checks/test-suit/axvisor/boards.toml`。两份清单目前都注释了对应的板测。
