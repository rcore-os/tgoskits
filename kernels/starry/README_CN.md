# Starry

[English](README.md) | 中文

Starry 是集成在 TGOSKits 根工作区 `kernels/starry` 下的 Linux 兼容内核。Cargo 工作区、`cargo xtask` 入口和依赖锁定都由仓库根目录维护，因此本文的命令均应在 TGOSKits 检出目录的根执行。

## 1. 工作区定位

Starry 在共享运行时、平台契约和设备能力之上，实现进程、地址空间、信号、文件系统和 Linux 系统调用语义。内核和平台入口均参加根 Cargo 工作区。

### 1.1 软件包

根 `Cargo.toml` 统一登记下列软件包，并负责解析它们的依赖和功能开关。

| 包 | 目录 | 职责 |
| --- | --- | --- |
| `starry` | `kernels/starry/`（仓库根目录下） | Linux 兼容内核库及主核、次核启动入口 |
| `axplat-dyn-starry` | `platforms/axplat-dyn/bin/starry/`（仓库根目录下） | 将动态平台和内核入口组合为 `starry` 启动镜像 |

官方平台包通过 `starry::platform` 导出板级实现 `Machine`。主核调用 `starry::Kernel::<Machine>::new(boot).run()`，通过运行时选择内存根或磁盘根，再启动首个用户进程；次核调用 `starry::Kernel::<Machine>::start_secondary(boot)`。外部平台可以用 `.run_with_syscall_handler(handler)` 在发布首个用户进程前安装处理器。该处理器在权限过滤和系统调用入口跟踪之后处理指定调用，也可将其交回 Linux 系统调用表。`user_abi` 公开用户态执行、地址访问和信号帧接口。[独立消费示例](../../tests/contracts/starry-abi-consumer/)

`starry` 库的 `linux` 功能包含现有的 Linux 进程、系统调用和内置信号帧实现，官方平台包始终选择该功能。外部软件包可关闭 `starry` 库的默认功能，使用 `starry::user_abi` 提供的通用接口。支持的体系结构可单独开启 `native-abi`，使用内置信号帧后端。

官方平台包关闭默认功能时，可从内存根查找并执行 `/init`。该配置保留本机 Unix 套接字和设备事件接口，IPv4、IPv6、链路层与虚拟机套接字需要 `net` 功能。图形、输入、USB 和实时时钟分别由 `graphics`、`input`、`usb` 和 `rtc` 启用。调试器的寄存器操作与单步执行需要 `ptrace-registers`，且要求所选体系结构具备相应后端。

### 1.2 源码目录

`src/boot/` 包含内核启动入口与首个用户进程初始化，`src/signal/` 实现信号，`src/user_abi/memory/` 实现用户态内存访问。平台负责最终镜像链接，通过链接参数选用内核提供的 `linker.x`。`lkm/` 保存可加载内核模块，`docs/` 保存子系统说明。

Starry 应用和运行场景位于仓库根目录的 `apps/starry/`。共享运行时、文件系统和网络组件位于 `components/`，设备驱动位于 `drivers/`。

## 2. 快速开始

集成流程从 TGOSKits 根目录开始。项目容器已经包含 Rust 工具链、QEMU 和常用交叉编译依赖。

### 2.1 环境准备

克隆集成仓库并进入根目录：

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits
```

使用项目容器时，把当前检出目录挂载到 `/workspace`，并把该目录作为工作目录：

```bash
docker pull ghcr.io/rcore-os/tgoskits-container:latest
docker run -it --rm \
  -v "$(pwd)":/workspace \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest
```

手工配置环境时，按根目录 `README.md` 安装仓库级依赖；运行 QEMU 还需要所选架构对应的 `qemu-system-<arch>`。

### 2.2 准备并运行

目标不是默认配置时，先选择板级配置，再准备托管 rootfs 并启动 QEMU。以下示例使用 x86_64：

```bash
cargo xtask starry defconfig qemu-x86_64
cargo xtask starry rootfs --arch x86_64
cargo xtask starry qemu --arch x86_64
```

其他 QEMU 目标使用同一流程，例如 AArch64：

```bash
cargo xtask starry defconfig qemu-aarch64
cargo xtask starry rootfs --arch aarch64
cargo xtask starry qemu --arch aarch64
```

`cargo xtask starry qemu` 会在需要时重新构建。`--rootfs <IMAGE>` 可以选择托管镜像别名或显式路径，`--rootfs-write-policy persist` 可以让来宾磁盘写入跨运行保留。

### 2.3 验证入口

验证使用仓库根目录的任务工具，不使用原生全工作区 `cargo test` 或 `cargo clippy`：

```bash
cargo xtask clippy --package starry
cargo xtask test
cargo xtask starry test qemu --arch x86_64
```

`cargo xtask test` 运行标准库测试白名单中当前登记的包；改动已经提交后，可以用 `cargo xtask test --since <REF>` 选择受影响的包。QEMU 测试验证对应运行路径，包级测试和静态检查分别覆盖各自的既定边界。

### 2.4 内核热切换（实验）

`axplat-dyn-starry` 的 `kexec` 功能在 AArch64 和 RISC-V64 上启用 `kexec_file_load(2)`、`kexec_load(2)`、`reboot(LINUX_REBOOT_CMD_KEXEC)`，以及 `/sys/kernel/kexec/loaded`（与兼容符号链接 `/sys/kernel/kexec_loaded`）和 `/proc/sys/kernel/kexec_load_disabled`。冷启动命令行还需包含 `kexec`。仅支持设备树直启、单处理器、单 NVMe 根盘且无额外端点或热插拔的 QEMU `virt`，AArch64 须关闭 ITS。`kexec_file_load(2)` 接受带版本化 `Someboot` 热入口声明的 ELF64 `ET_DYN`；`kexec_load(2)` 按 Linux 物理段协议接受用户态准备的段数组并在关 MMU 跳板中完成无冲突搬运与冷入口交接（支持与 `/proc/iomem`、`/sys/firmware/fdt` 配合装载标准 `Image` 与修补后的 DTB）。不支持签名验证、kdump 或 `KEXEC_PRESERVE_CONTEXT`。

装载和卸载要求初始用户命名空间中的 `CAP_SYS_BOOT`，且未通过向 `/proc/sys/kernel/kexec_load_disabled` 写入 `1` 永久锁死。`kexec::sys_kexec_file_load` 先识别目标，再检查归档和命令行，最后校验重定位并替换镜像；`kexec::sys_kexec_load` 按 Linux 检查顺序校验标志、体系结构掩码、物理内存边界、段重叠、总容量上限（半数内存）以及 RISC-V64 FDT 段。两种路径失败时原镜像均保持不变，`/sys/kernel/kexec_loaded` 实时反映默认镜像槽是否已装载。内核模块一旦开始执行初始化代码，本次启动不再允许装载或切换，但仍可卸载镜像。

切换前调用方应执行 `sync()`。只有初始 PID 命名空间的 init 独占任务槽时才能发起切换；仍有其他任务时返回 `EBUSY`。`kexec_file_load(2)` 经 `KexecImage::commit` 封存交接记录并进入热入口；`kexec_load(2)` 经 `RawKexecImage::commit` 在设备停运后通过 `RelocateTrampoline` 关 MMU 搬运所有页并跳转到目标入口。停运失败时记录 `runtime_handoff_failed` 并复位，不能返回旧用户态。普通关机和重启的同步约定不变。

按[测试指南](../../tests/system/starry/GUIDE.md)运行 `kexec-abi`、`kexec-unsupported`、`kexec-its`、`kexec-two-hop` 和 `kexec-load-boot`。`kexec-two-hop` 在同一 QEMU 进程内连续执行两次 `kexec_file_load` 热切换，`kexec-load-boot` 通过 `/proc/iomem`、`/sys/firmware/fdt` 和 `kexec_load(2)` 完成原始 `Image` 搬运与启动。

## 3. 文档

快速开始、构建和运行参考位于文档站点。OpenRC 启动等子系统说明保存在 `docs/`。

- [Starry 快速开始](../../docs/docs/quickstart/starry.md)
- [Starry 构建概览](../../docs/docs/build/starry/overview.md)
- [OpenRC 启动说明](./docs/openrc.md)
- [上游项目](https://github.com/Starry-OS/StarryOS)

## 4. 许可证

Starry 采用 Apache License 2.0。详情见 [LICENSE](./LICENSE) 和 [NOTICE](./NOTICE)。
