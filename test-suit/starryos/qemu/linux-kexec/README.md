# Linux kexec 接收用例

本用例通过 `cargo xtask starry test qemu` 在一个单核 QEMU `virt` 实例内先启动 Linux，再由 Linux 装载并跳转到 StarryOS。用例验证两种冷启动无法覆盖的交接条件：AArch64 的 `Image` 头必须为 BSS 和启动栈预留空间，避免 initrd 与内核重叠；RISC-V 的入口必须能处理 Linux 交接时关闭浮点单元的状态。

## 1. 运行方式

在仓库根目录运行以下命令。主机需要对应架构的 `qemu-system-<arch>`、`<arch>-linux-musl-gcc` 和仓库的 Rust 工具链。[prepare.py](prepare.py) 由 [prepare.toml](prepare.toml) 触发，按 `AXBUILD_ARCH` 选择 Linux 构建架构、配置片段和串口，两个 PID 1 程序共用同一份源码。

### 1.1 构建固定版本

[prepare.py](prepare.py) 下载并校验 Linux v7.1，使用 [arm64 配置](linux-arm64.config) 或 [RISC-V 配置](linux-riscv64.config) 执行 `allnoconfig`，确认启用 `CONFIG_KEXEC_FILE` 后构建 `Image`，由 `cargo xtask starry test qemu` 启动 QEMU 并通过 `qemu-<arch>.toml` 的 `[[shell_check_steps]]` 校验串口输出：

```bash
cargo xtask starry test qemu --arch aarch64 -c linux-kexec
cargo xtask starry test qemu --arch riscv64 -c linux-kexec
```

每次构建使用独立的源码树和输出目录。缓存位于 `TGOS_LINUX_KEXEC_CACHE_DIR`、`RUNNER_TEMP`、`XDG_CACHE_HOME` 或默认的 `~/.cache` 下的 `tgos-linux-kexec` 目录，按 Linux 版本、架构和配置内容区分镜像。缺少 `bc` 时脚本从校验过的 GNU bc 1.07.1 源码构建。设置 `TGOS_FORCE_BC_FALLBACK=1` 可绕过镜像缓存验证这条路径。

### 1.2 使用已有镜像

排查启动问题时，可设置 `TGOS_LINUX_KEXEC_IMAGE` 指向对应架构启用 `CONFIG_KEXEC_FILE=y` 的已有 Linux `Image`，跳过 Linux 构建：

```bash
TGOS_LINUX_KEXEC_IMAGE=/path/to/arm64/Image cargo xtask starry test qemu --arch aarch64 -c linux-kexec
TGOS_LINUX_KEXEC_IMAGE=/path/to/riscv/Image cargo xtask starry test qemu --arch riscv64 -c linux-kexec
```

两种方式都会由 `cargo xtask` 自动构建 StarryOS 并打包两份 initramfs。StarryOS 镜像来自本次构建报告的 ELF 旁的 `.bin` 文件，不作为 QEMU 的冷启动镜像。

## 2. 结果判定

串口必须按顺序各输出一次以下标记（由 `qemu-<arch>.toml` 的 `[[shell_check_steps]]` 校验）。第一条只证明装载成功，不能证明新内核已接管执行。

1. [linux-init.c](linux-init.c) 调用 `kexec_file_load` 装载 StarryOS 和第二份 initramfs，输出 `LINUX_KEXEC_LOADED` 后执行 `reboot(KEXEC)`。
2. [starry-init.c](starry-init.c) 确认自身是 PID 1、收到 `linux-kexec` 参数且读到第二份归档独有的 `/handoff-token` 内容，输出 `STARRY_LINUX_KEXEC_PASSED` 后关机。

QEMU 使用 `-no-reboot`，复位不会重新启动 Linux。失败标记、标记缺失或乱序、QEMU 异常退出及 30 秒超时都会导致检查失败。

## 3. 自动检查

[Starry 检查清单](../../../../.github/ci/checks/starry.toml) 分别为 `starry:aarch64` 和 `starry:riscv64` 保留独立任务。本用例在 `qemu-<arch>.toml` 中标记 `[axbuild] standalone = true`，默认 `starry test qemu` 批次直接启动 StarryOS，不运行本用例。本用例也不验证由 StarryOS 发起的 kexec。
