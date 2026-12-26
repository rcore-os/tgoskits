---
sidebar_position: 3
sidebar_label: "运行"
---

# StarryOS 运行

StarryOS 的 `qemu`、`uboot`、`board` 都先构建内核 ELF 并生成 AXBT sidecar。QEMU 运行在此基础上选择 rootfs、读取启动 TOML、补充显式 SMP，并以配置要求决定是否准备 BIN。

## 1. QEMU 启动

QEMU 路径先读取启动 TOML、解析根盘并更新 QEMU 参数，再由 `run_qemu_artifact()` 构建内核 ELF。默认根盘由 `qemu()` 在读取 TOML 后准备，显式根盘由 `qemu_with_explicit_rootfs()` 在读取 TOML 前解析与准备。显式指定 initramfs 且未接根盘时，可以从内存根启动。

```mermaid
flowchart TD
    A["starry qemu"] --> B["解析请求 / Build Config"]
    B --> C["读取 QEMU TOML，按需准备根盘"]
    C --> D["按需更新根盘参数，应用显式 --smp"]
    D --> E["构建 ELF + AXBT map"]
    E --> F["准备启动载荷并运行 QEMU"]
```

未给出 `--qemu-config` 时，默认路径为：

```text
platforms/examples/axplat-dyn/starryos/configs/qemu/qemu-<arch>.toml
```

启动 TOML 中的 `args` 提供 machine、CPU 和设备拓扑，`--smp` 可以替换或追加 `-smp`。根盘准备会按平台更新 `-drive`，并可补齐缺失的根盘或用户网络参数。配置启用 `uefi` 后，ostool 会为当前架构准备 OVMF 和启动用的 EFI 系统分区。

### 1.1 根文件系统

`starry/rootfs.rs` 按下列优先级选择 QEMU rootfs：

1. `--rootfs <IMAGE>`，先经 image storage 解析；
2. 默认 managed rootfs，即当前 arch 的 `rootfs-<arch>-alpine.img`。

在默认 QEMU 路径中，axbuild 确保 managed 镜像已存在，再通过 `patch_rootfs()` 更新 QEMU `-drive`。显式 rootfs 同样经过路径解析和存在性检查；它不会被默认镜像覆盖。

`rootfs` patch 同时依据 QEMU drive 合同处理启动和网络所需参数。应用和测试用例可声明自己的 rootfs 与资产流程，因此其行为以各 case 的 TOML 为准。

磁盘根初始化经 `ax-runtime::fs` 调用共享的 `ax_fs_ng::root` 准备管线。`RootRequest` 只解析根身份和 `ro`/`rw` 挂载方式；实际磁盘根由独立启动策略自动检查分区和文件系统增长，无需额外扩容参数，默认选盘也使用相同策略。GPT 与 MBR 分区只向后续连续空闲区增长；整盘 ext4、已经扩大的分区单独检查文件系统容量。分区起点、GUID/PARTUUID、文件系统 UUID 和已有文件保持不变。

共享 `RootSelector` 支持 `root=UUID=<文件系统 UUID>`，与 `PARTUUID` 分别选择文件系统和分区身份。ext4 标准 UUID 以及 FAT16/FAT32 的 `XXXX-XXXX` 卷序列号均可用于分区或整盘根，忽略十六进制字母大小写；无关设备扫描或身份读取、校验失败仅跳过对应候选。目标未找到或已确认身份重复时仍失败，不回退其他根盘；内存不足保留原始错误。根身份选择独立于该卷是否支持自动扩容。

普通 mount 和内存根不执行启动扩容；`ro` 或只读设备不增长。分区增长、原生文件系统增长和正常挂载分别处理结果：扩容失败会记录，重新验证同一卷后仍可正常挂载时继续启动；正常挂载或恢复失败才阻止发布磁盘根。若 initramfs 中的 `/init` 或 `rdinit` 目标可用，仍保留内存根。完整持久化顺序、支持的文件系统能力及失败边界见 [AxVisor 根扩容](../axvisor/runtime)。

### 1.2 启动产物

基础 Cargo 构建保留 ELF。ostool 的 `QemuConfig::requires_bin_artifact()` 在 `uefi = true` 或 `to_bin = true` 时为 QEMU 准备 BIN。x86_64 与 LoongArch64 的默认配置使用 UEFI。直接启动配置可以通过 `to_bin = true` 选择 BIN，否则沿用 ELF。

应用和测试用例的 rootfs 写入语义由 QEMU TOML 的 `rootfs_write_policy` 与 `patch_rootfs()` 控制。测试路径固定使用 `discard`，应用路径默认 `discard` 但可显式声明 `persist`；`discard` 只让 rootfs drive 进入写时复制，避免全局 `-snapshot` 影响 EFI pflash/ESP 等非 rootfs 设备。

## 2. U-Boot 启动

`cargo xtask starry uboot` 读取 `--uboot-config`；未提供时使用 ostool 的 U-Boot 配置发现。构建完成的 ELF 先生成 AXBT map，并按可选 ITS 生成 uImage，再由 `run_prepared_uboot()` 启动。

## 3. 板卡启动

`cargo xtask starry board` 通过 ostool-server 运行。显式 `--board-config` 优先；否则在 workspace 中为当前 Cargo 配置查找或创建 board run config。axbuild 先构建并后处理 ELF，再使用 Cargo 配置的 `to_bin` 调用 `board_prepared_elf()`。

## 4. 命令示例

这些命令分别展示默认 managed rootfs、显式启动配置和两个非 QEMU 运行目标。

```bash
# 默认 riscv64 QEMU 与 managed rootfs
cargo xtask starry qemu

# 指定 rootfs 与启动配置
cargo xtask starry qemu --arch aarch64 \
  --rootfs rootfs-aarch64-alpine.img \
  --qemu-config platforms/examples/axplat-dyn/starryos/configs/qemu/qemu-aarch64.toml --smp 4

# U-Boot 与板卡
cargo xtask starry uboot --uboot-config path/to/uboot.toml
cargo xtask starry board --board-config path/to/board.toml
```
