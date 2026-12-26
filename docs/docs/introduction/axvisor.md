---
sidebar_position: 5
sidebar_label: "Axvisor"
---

# Axvisor 简介

Axvisor 是构建在 ArceOS 运行时基础设施之上的 Type-I Hypervisor。它直接使用硬件虚拟化扩展运行客户机（Guest），并通过管理控制台操作虚拟机。仓库提供 Linux、ArceOS 和 Zephyr 等客户机场景。

## 1. 系统组成

`kernels/axvisor/src/` 负责管理界面、客户机启动和设备编排。虚拟机监视器（VMM）通过 `components/virtualization/` 下的可复用组件管理虚拟 CPU、内存和设备。

### 1.1 虚拟机执行

`axvm` 负责 VM 和 vCPU 的执行循环，`axvm-types` 定义共享的运行与退出协议，`axdevice` 管理客户机可见的虚拟设备。Axvisor 的 `AxvmManager` 根据客户机清单创建和运行 VM。 [Axvisor 架构](../architecture/axvisor/overview.md)

### 1.2 宿主与客户机配置

宿主预设由 `tools/axbuild/src/axvisor/config/presets/` 维护。客户机配置位于 `platforms/axplat-dyn/boards/<board>/axvisor/guests/` 或应用场景目录，描述内存、vCPU、镜像和虚拟设备。构建配置中的 `vm_configs` 负责打包客户机资源，宿主启动参数 `axvisor.vm_start=` 则选择随宿主启动的客户机。 [客户机配置](../architecture/axvisor/guest-configuration.md)

## 2. 架构与平台

宿主预设定义架构与虚拟化能力，`platforms/axplat-dyn/boards/qemu-<arch>/axvisor/` 中的模板再选择模拟器、固件和运行设备。QEMU 中的客户机启动用例位于 `tests/system/axvisor/qemu/`。

### 2.1 QEMU

不同架构需要相应的虚拟化扩展。下表区分宿主的默认预设和关键运行条件。

| 架构 | 默认预设 | QEMU 运行条件 |
| --- | --- | --- |
| AArch64 | `qemu-aarch64` | `virt`，启用虚拟化与 GICv3 |
| RISC-V 64 | `qemu-riscv64` | `virt`，使用 RISC-V H 扩展与 `sstc` |
| x86_64 | `qemu-x86_64` | `q35` 与 UEFI，默认使用 KVM，测试区分 VMX 与 SVM |
| LoongArch64 | `qemu-loongarch64` | `virt` 与 OVMF，使用具备 LVZ 扩展的 QEMU |

完成[环境准备](../quickstart/overview.md)后，在仓库根目录运行 `cargo xtask axvisor config ls` 可查看预设及其目标。以下两条命令在同一检出中选择 AArch64 预设并启动宿主。要自动启动客户机，还需配置客户机资产和前文的宿主启动参数。

```bash
cargo xtask axvisor defconfig qemu-aarch64
cargo xtask axvisor qemu
```

LoongArch64 可使用 `tools/containers/Dockerfile.axvisor-lvz` 构建的专用镜像。客户机资产和运行命令见 [Axvisor 快速上手](../quickstart/axvisor.md)和[开发环境](../quickstart/overview.md)。

### 2.2 实体板卡

`cargo xtask axvisor test board --list` 列出板测用例，默认板测从 `tests/system/axvisor/` 和 `tests/benchmarks/axvisor/` 递归查找 `board-*.toml`。常规板测多位于套件的 `board/`，龙芯 3A6000 LL 的启动用例则位于 `normal/board-loongson-3a6000-ll/`。应用场景位于 `apps/axvisor/`，可用 `cargo xtask axvisor app board --list` 查看，实际运行时通过 `--app` 选中应用。

| 开发板 | 架构或 SoC | 代表性用例或预设 | 自托管 CI |
| --- | --- | --- | --- |
| OrangePi 5 Plus | AArch64 / RK3588 | Linux 客户机、多客户机联调和性能基准 | 已登记 |
| Phytium Pi | AArch64 / E2000 | Linux 客户机启动 | 已登记 |
| ROC-RK3568-PC | AArch64 / RK3568 | Linux 客户机启动 | 已登记 |
| ASUS NUC15 CRH | x86_64 / VMX | Linux 客户机启动 | 已登记 |
| 龙芯 3A6000 LL | LoongArch64 | Linux 客户机启动 | 已登记 |
| RDK-S100、ROCK 4D | AArch64 | 可手动运行的 Linux 客户机启动用例 | 未登记 |
| TAC E400 | AArch64 | `tac-e400` 构建预设 | 未登记 |

自托管 CI 的功能检查和性能基准分别由 `.github/ci/checks/axvisor.toml`、`.github/ci/checks/axvisor-nightly.toml` 和 `.github/ci/checks/benchmarks.toml` 登记。板卡资产准备、U-Boot 路径与完整选择方式见 [Axvisor 测试与应用](../build/axvisor/test.md)和[性能基准验证](../ci/testing/benchmarks.md)。
