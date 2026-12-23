# StarryOS 嵌套虚拟化与自编译实验环境

本目录提供面向 `x86_64` 硬件虚拟化加速、客户机内离线编译 StarryOS 以及内层 `qemu-system-x86_64` 嵌套启动验证的持久化实验环境。镜像构建脚本 `build-rootfs.sh` 复用 `apps/starry/cmux-tui` 多终端代理叠加层，开机不自动执行耗时内核编译，由开发者或客户机内的 Claude Code、Codex CLI 按需触发编译与内层虚拟机引导。该目录已列入 `apps/.ignore`，不纳入无 KVM 的常规持续集成矩阵。

## 1. 镜像构成与持久化机制

`qemu-x86_64.toml` 与 `qemu-x86_64-interactive.toml` 均采用 `mode = "app-owned"` 委托 `build-rootfs.sh` 生成 `32 GiB` 稀疏 `ext4` 镜像 `target/axbuild/rootfs/rootfs-x86_64-kvm.img`（宿主机实际物理块占用约 `6.8 GiB`）。首次构建在宿主机侧一次性完成离线工具链和依赖注入并写入校验戳 `/opt/.starry-kvm-base-stamp`，后续启动先经 `e2fsck -fy` 回放日志再直接复用已有镜像。

### 1.1 预置工具链与运行组件

`build-rootfs.sh` 基于默认 `x86_64` Alpine 根文件系统整合五部分运行时资产，使客户机无需访问外网即可离线编译内核并启动内层虚拟机：

| 客户机路径 | 组件来源与职责说明 |
| --- | --- |
| `/opt/rust-toolchain` 与 `/usr/local/bin/rustc`、`cargo`、`llvm-objcopy` | 固定版 `nightly-2026-11-13-x86_64-unknown-linux-musl` 工具链，含 `rust-src`、`x86_64-unknown-none` 标准库、`rust-lld` 与 `llvm-tools` |
| `/opt/cargo-vendor` 与 `/root/.cargo/config.toml` | 宿主机通过 `cargo vendor --sync` 预拉取的工作区与 `build-std` 离线依赖源，并配置 `[host] rustflags = ["-Ctarget-feature=-crt-static"]` 以支持构建脚本动态加载 `libclang.so` |
| `/opt/starry-target` 与 `/opt/starry-selfbuilt` | 跨重启持久化的 `CARGO_TARGET_DIR`（约 `646 MiB`）及自编译产出的 `starryos`、`starryos.bin` 存放目录 |
| `/opt/nested-kvm` 与 `/usr/local/bin/qemu-system-x86_64` | 宿主机 `qemu-system-x86_64` 及其私有 `glibc` 动态库、ROM 固件、OVMF `code.fd`/`vars.fd`、极速验收 `init.cpio` 以及 `4 GiB` 二层完整代理根镜像 `inner-agents-rootfs.img` |
| `/usr/local/bin/cmux-tui`、`claude`、`codex`、`dropbear`、`node` | 复用 `apps/starry/cmux-tui/prebuild.sh` 生成的多终端代理协同工具链及 Alpine 离线 C/Clang/CMake 编译包 |

上述编译路径与 `LIBCLANG_PATH=/usr/lib/llvm21/lib` 统一由 `/etc/profile.d/starry-kvm-sdk.sh` 自动导出，交互 Shell 与各终端代理可直接调用。

### 1.2 内层内核构建与启动流程

客户机内预置 `build-inner-starry` 与 `run-inner-starry` 两个辅助命令。`build-inner-starry` 默认采用低内存开销的 `profile.release.lto = "off"`、`codegen-units = 1` 与 `-Cdebuginfo=0` 配置（峰值 RSS 约 `1.45 GiB`，同时支持 `--lto` 与 `--debuginfo` 可选参数），离线构建 `x86_64-unknown-none` 内核并持久化至 `/opt/starry-selfbuilt/starryos.bin`；`run-inner-starry` 将其封装为虚拟 FAT 系统分区下的 `EFI/BOOT/BOOTX64.EFI`，连同 `rdinit=/init -- <token>` 启动参数与 `initramfs.cpio` 交给内层 `qemu-system-x86_64` 引导，待内层 PID 1 `inner_init.c` 完成进程派生和文件读写校验后收集耗时。外层代理修改代码、编译与内层沙盒验证的数据流关系见下图：

```mermaid
flowchart LR
    Agent["外层 StarryOS: Claude / Codex 终端"] -->|"修改源码"| Src["/root/workspace"]
    Agent -->|"执行 build-inner-starry"| Cargo["离线 Cargo + /opt/starry-target"]
    Cargo -->|"生成 starryos.bin"| Runner["run-inner-starry"]
    Runner -->|"组装 BOOTX64.EFI + initramfs.cpio"| InnerQemu["内层 qemu-system-x86_64 OVMF"]
    InnerQemu -->|"回传串口日志与耗时"| Agent
```

`apps/starry/kvm/build-x86_64-unknown-none.toml` 默认开启 `starry-kernel/kvm` 特性并在第一层 StarryOS 中暴露纯 Rust 实现的 `/dev/kvm`（字符设备 `10:232`）。`run-inner-starry` 检测到 `/dev/kvm` 可读写时自动启用 `-enable-kvm -cpu host` 嵌套硬件虚拟化（也可通过 `--kvm` 或 `--tcg` 显式指定加速模式进行性能对照）。

## 2. 运行与联调入口

本目录支持快速工具链自检与持久化交互开发两种运行模式，分别采用 `discard` 与 `persist` 磁盘写策略。

### 2.1 环境就绪自检

修改 `build-rootfs.sh` 或客户机辅助脚本后，可执行非交互冒烟配置验证离线 Rust/C 工具链、`libclang.so` 动态加载、多代理二进制以及内层 `qemu-system-x86_64` 是否全部就绪：

```bash
cargo xtask starry app qemu -t kvm --arch x86_64
```

该模式在约 `17 s` 内完成 `/usr/bin/kvm-env-smoke.sh` 检查（含离线工具链、代理二进制以及对 `/dev/kvm` 发起原始系统调用与真实硬件 `VMRUN` 自检的 `/usr/local/bin/kvm-self-test`）并输出 `STARRY_KVM_ENV_READY`，不会在启动阶段触发耗时的全量内核编译。

### 2.2 交互式双代理自编译与内层启动

日常内核优化与 `/dev/kvm` 开发使用 `qemu-x86_64-interactive.toml`（`-enable-kvm -cpu host -smp 4 -m 16G` 并开启 `rootfs_write_policy = "persist"`），可通过本地启动脚本拉起并自动将宿主机当前分支浅克隆至 `/root/workspace`：

```bash
bash .starry-cmux/local-tools/start-qemu.sh --kvm
```

进入客户机（或由宿主机总控向内部 Claude Code、Codex CLI 派发指令）后，按需依次调用两条预置命令即可在 StarryOS 内部完成新内核编译与内层 QEMU 引导验证：

```sh
build-inner-starry
run-inner-starry
```

如需针对某个内核改动编写专门的内层 PID 1 测试程序，可通过 `run-inner-starry --init-c /path/to/test.c` 自动静态编译自定义 C 测例并打入内层 `initramfs.cpio` 运行；如需在第二层（内层 QEMU）的自编译 StarryOS 中挂载完整用户态并使用 `Node.js v24`、`Claude Code`、`Codex CLI` 与 `cmux-tui`（自动从第一层同步认证凭据并开启双层用户态网络），可执行：

```sh
run-inner-starry --kvm --with-agents
run-inner-starry --kvm --with-agents --smoke-agents
```

其中 `--with-agents` 进入第二层硬件加速交互终端（退出执行 `poweroff` 返回第一层），`--smoke-agents` 则非交互跑完第二层 `node`、`claude`、`codex`、`git` 与五阶段 `cmux-tui` 双代理协同自检。此外，镜像内还预置了双套性能评测工具链：网络基准工具 `net-io-bench` 与编排脚本 `bench-inner-net`（对比双层 KVM 与软件模拟下的环回及 `virtio-net-pci` 跨层延迟和吞吐），以及计算与内存虚拟化基准套件 `spec-compute-bench`、Alpine 官方 `sysbench 1.0.20` 与编排脚本 `bench-inner-spec`（可执行 `bench-inner-spec --compare --multi-vm 2` 一键对比 L1 KVM、L2 纯 Rust `/dev/kvm`、L2 软件 TCG 以及多台并发嵌套 L2 KVM 虚拟机的 `SPECint` 指针追踪/压缩、`SPECfp` AVX2/FMA 双精度矩阵乘、`STREAM Triad` 四级 NPT 内存带宽和 `sysbench` 多核指标）。
