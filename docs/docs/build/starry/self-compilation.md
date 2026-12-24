---
sidebar_position: 9
sidebar_label: "自编译"
---

# StarryOS 自编译

## 1. x86_64 Starry App 运行

x86_64 自编译的唯一主入口是：

```bash
cargo xtask starry app qemu -t selfhost/selfhost-full-kernel --arch x86_64
```

该命令使用项目的 Starry app runner：构建种子内核、创建或复用 app 专用 rootfs、执行
`prebuild.sh`、注入 overlay，并通过有序 shell-check 步骤启动来宾 runner。它不依赖
`scripts/self-compile.sh`、`expect`、loop mount 或 host sudo。

### 1.1 来宾流程

首次运行时，app runner 从默认 Alpine rootfs 创建受管理的
`rootfs-x86_64-selfhost.img`，并由 prebuild 扩容到 32 GiB。prebuild 会把当前 checkout
（包含未提交修改）和 source metadata 打包注入 rootfs。它还会从 Rust 官方发布站点下载并
校验固定 nightly 的六个组件，在 host 侧预解压为单一非压缩 tar 后注入；不复制 host 已安装
的 Rust 或 GNU 工具链。

QEMU 通过 user-mode networking 联网。来宾 runner 会：

1. 用 `apk` 安装构建依赖、`libudev-zero-dev`、git 和 curl；
2. 将预处理的 `nightly-2026-11-13-x86_64-unknown-linux-musl` Rust toolchain 解包到 rootfs，
   并在 MemoryFs 中安装 rustup；
3. 使用构建器生成最终 ELF 旁的 AXBT map，不再安装内核符号注入工具；
4. 将源码解包到 `/tmp`，但把 canonical `target/` 链接到持久化的
   `/opt/starry-selfhost-target`，使用两个 Cargo jobs 编译 musl-host `tg-xtask`，然后执行
   `tg-xtask starry build -c apps/starry/selfhost/build-x86_64-unknown-none.toml --arch x86_64`；
5. 将生成的 ELF 持久化为 `/opt/starryos-selfbuilt`，并输出 `SELF_COMPILE_SUCCESS`。

失败会输出 `SELF_COMPILE_FAILED` 并让 app 命令以非零状态退出。成功前会先 `sync`，因此
app runner 检测到成功标记后可安全结束 QEMU。来宾还会把当前构建阶段写入 rootfs；若内核
在编译中途异常重启，下一次登录会输出包含中断阶段的失败标记，而不会等待到全局超时。

来宾的 Rust host 是 `x86_64-unknown-linux-musl`，静态 musl 不支持 `dlopen`，主机
build script 无法加载 libclang。runner 仅在构建内核前设置
`CARGO_UNSTABLE_HOST_CONFIG=true`、`CARGO_UNSTABLE_TARGET_APPLIES_TO_HOST=true` 与
`CARGO_HOST_RUSTFLAGS="-C target-feature=-crt-static"`，不写配置文件，不改变裸目标。
已安装 musl Rust 工具链、裸机目标和 libclang 的客机重启后，可用以下命令离线验证。
输出 `SELFHOST_HOST_DLOPEN_PASS` 表示验证通过。

```sh
export PATH="/root/.rustup/toolchains/nightly-2026-11-13-x86_64-unknown-linux-musl/bin:$PATH"
/bin/sh /opt/test-host-build-script-dlopen.sh
```

### 1.2 前置条件

- Linux x86_64 host，并可读写 `/dev/kvm`；本应用依赖 `qemu-x86_64.toml` 中成对配置的
  `-accel kvm` 与 `-cpu host`，app runner 不会自动加入 KVM 加速参数；
- `qemu-system-x86_64`、`debugfs` 和 ext4 resize 工具；OVMF 由 `cargo xtask ovmf`
  下载并校验，首次运行需要网络；
- host 和 QEMU guest 都可访问网络。

正常流程不需要 sudo。第一次运行需要下载 Rust 官方组件、Alpine 包和 Cargo crates，后续运行
复用 app rootfs 中的系统包、Rust 和 Cargo 缓存。

检查当前加速器配置需要 Python 3.11+ 和 QEMU 10.2+，不会启动客机：

```bash
python3 apps/starry/selfhost/selfhost-full-kernel/test-kvm.py
```

脚本通过 QMP 查询当前启用的加速器，仅 `enabled` 为 `kvm` 时成功；`/dev/kvm` 不存在或不可读写时退出 77（SKIP）。

### 1.3 检查并启动自编译产物

app 成功后，先确认 rootfs 中的产物非空：

```bash
ROOTFS="${TGOS_IMAGE_EXTRACT_DIR:-$PWD/target/axbuild/rootfs}/rootfs-x86_64-selfhost.img"
debugfs -R 'stat /opt/starryos-selfbuilt' "$ROOTFS"
```

可选的二次启动烟测仍使用现有脚本，但它只消费 app 生成的 rootfs，不再调用
`self-compile.sh`：

```bash
scripts/run-selfbuilt-kernel.sh --arch x86_64
```

脚本会重新从 rootfs 提取 ELF，转换为 EFI payload，通过 `cargo xtask ovmf --arch x86_64`
取得与其他 QEMU 流程相同的 CODE/VARS 后启动。

### 1.4 发布阶段回归

在仓库根目录运行：

```bash
sh apps/starry/selfhost/selfhost-full-kernel/test-publish-artifact.sh
```

此命令通过 `guest-selfbuild.sh --publish-only SOURCE_DIR ARTIFACT` 执行真实发布阶段。
用例核对裸目标的发布内容、执行权限和字节数，并验证仅有旧 musl 产物或裸目标缺失时
均退出 1、且不生成发布文件。发布阶段回归可在宿主运行，完整自编译和二次启动使用前文入口。

## 2. 旧离线自举脚本状态

早期的 riscv64 Debian selfhost 流程依赖 `scripts/prepare-selfhost-rootfs.sh`、
`scripts/self-compile.sh` 和 `scripts/filter-workspace.sh`。这三个脚本已经删除：它们仍使用
已移除的 StarryOS `qemu` feature、旧 nightly 和旧的 bare-target 产物契约，无法按当前
workspace 完成依赖准备、内核构建或产物定位。

本文当前维护的入口是上文的 x86_64 Starry app runner，不提供可用的 riscv64 自编译命令。
`selfhost-full-kernel` 仍保留 `qemu-riscv64.toml`、RISC-V build config 和 app 内的
`sh/self-compile.sh`，但同一 case 的 `prebuild.sh` 会在 staging 前拒绝非 x86_64，因此这些
资产不构成完整、已验证的 RISC-V 自编译路径；文件存在也不能证明该路径可运行。未来恢复或
验证 RISC-V 能力时，需要基于现役 `cargo xtask starry` 和 app runner 重新适配工具链、构建
特性、workspace 依赖和产物路径，不能复用已删除 host 脚本中的旧命令。
`scripts/run-selfbuilt-kernel.sh` 仍保留，用于检查或启动 app runner 生成的 x86_64 selfhost
产物。
