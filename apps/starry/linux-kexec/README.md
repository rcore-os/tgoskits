# Linux kexec 接收手工验证应用

本目录提供单核 QEMU `virt` 下的 Linux → StarryOS `kexec_file_load` 手工验证入口。用例在一个 QEMU 实例中先启动 Linux，再由 Linux 装载并跳转到本次构建的 StarryOS 与第二份 initramfs，用于排查或手工复现冷启动之外的内核交接问题。该目录列入 [apps/.ignore](../../.ignore)，不纳入主 CI 与夜间任务。

## 1. 运行方式

运行前需要在主机具备对应架构的 `qemu-system-<arch>`、`<arch>-linux-musl-gcc` 与仓库 Rust 工具链。[run.py](run.py) 通过 `cargo xtask starry build` 构建单核 StarryOS 镜像，通过 `cargo xtask image pack-initramfs` 打包两份 initramfs，随后拉起 QEMU 并核对串口标记。

### 1.1 使用已有 Linux 镜像

默认运行方式不从网络下载或编译 Linux 内核。排查交接问题时，传入已启用 `CONFIG_KEXEC_FILE=y` 的 Linux `Image` 路径（参数 `--linux-image` 或环境变量 `TGOS_LINUX_KEXEC_IMAGE`），或在本地缓存命中后直接复用：

```bash
python3 apps/starry/linux-kexec/run.py --arch aarch64 --linux-image /path/to/arm64/Image
python3 apps/starry/linux-kexec/run.py --arch riscv64 --linux-image /path/to/riscv/Image
```

使用本地缓存目录时，脚本按 Linux 版本、架构和配置片段哈希定位 `TGOS_LINUX_KEXEC_CACHE_DIR`、`XDG_CACHE_HOME` 或 `~/.cache` 下的 `tgos-linux-kexec` 目录，命中已有镜像后直接复用，避免重复编译。

### 1.2 显式构建固定 Linux 版本

本地没有可用 Linux `Image` 时，可显式附加 `--build-linux`，让 [run.py](run.py) 下载并校验 Linux v7.1，再按 [arm64 配置](linux-arm64.config) 或 [RISC-V 配置](linux-riscv64.config) 执行 `allnoconfig` 构建最小内核并写入本地缓存（需要主机安装 `bc`）：

```bash
python3 apps/starry/linux-kexec/run.py --arch aarch64 --build-linux
python3 apps/starry/linux-kexec/run.py --arch riscv64 --build-linux
```

首次构建完成后，后续执行无需再传 `--build-linux`，脚本会自动复用缓存中的 `Image`。

## 2. 交接验证与主 CI 覆盖

本应用的串口校验函数 `verify_serial_log()` 要求在单次 `-no-reboot` QEMU 运行中依次各输出一次交接与接收标记，任何失败标记、缺失、乱序或重复都会导致非零退出。

### 2.1 手工流程标记

两段最小 PID 1 程序共同证明第二内核接管成功，而不仅仅是装载调用返回成功：

1. [linux-init.c](linux-init.c) 调用 `kexec_file_load` 装载 `/starry.bin` 和 `/starry.cpio`，输出 `LINUX_KEXEC_LOADED` 后执行 `reboot(KEXEC)`。
2. [starry-init.c](starry-init.c) 验证自身为 PID 1、收到 `linux-kexec` 参数且读到第二份 initramfs 独有的 `/handoff-token` 内容，输出 `STARRY_LINUX_KEXEC_PASSED` 后关机。

上述流程只验证 Linux 交接到 StarryOS 的接收端，不验证由 StarryOS 发起的 kexec。

### 2.2 主 CI 等效防回归测试

主 CI 不编译或启动 Linux 内核，而是通过更快的确定性检查保护同一批底层不变量：

| 回归风险 | 主 CI 保护位置 | 验证方式 |
| --- | --- | --- |
| AArch64 `Image` 头 `image_size` 未覆盖 `.bss` 与 CPU0 启动栈 | `platforms/someboot/tests/direct_boot_handoff_contract.rs` 与 `scripts/axbuild/src/starry/build.rs` | 校验 `_head` 对 `__kernel_code_end` 的重定位及构建产物的 `ARM\x64` 头部 `image_size` |
| RISC-V 直接启动入口未在进入 Rust 前开放 `sstatus.FS` 并清零 `fcsr` | `platforms/someboot/tests/direct_boot_handoff_contract.rs` | 反汇编 `kernel_entry`，验证进入 `primary_head_entry` 前完成 FP 使能与 `fcsr` 清零 |
| 直接启动 `rdinit`、命令行与 initramfs 交接 | `test-suit/starryos/qemu/standard/host-initramfs/` | 在 AArch64 与 RISC-V 标准 QEMU 套件中启动 PID 1 验证参数与归档内容 |

这些主 CI 检查在每次 PR 阶段随宿主机测试与标准 QEMU 套件自动执行，无需维护额外的独立 runner 或外网 Linux 构建。
