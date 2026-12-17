# CI 容器环境

`Dockerfile` 提供 ArceOS、StarryOS、AxVisor 及宿主检查使用的公共环境，不含形式化验证器。`Dockerfile.axvisor-lvz` 和 `formal-verification/Dockerfile` 分别从公共镜像派生，按需提供 LoongArch LVZ 模拟器或 Verus。完整发布条件见[容器发布说明](../docs/docs/ci/publishing/containers.md)。

## 1. 镜像准备

固定宿主依赖在 Dockerfile 构建时准备，Starry 四架构的 QEMU 系统测试与内核测试还会预置锁定依赖与客户机资源。

公共镜像按照 [驱动清单](../drivers/net/aic8800/firmware.sha256) 下载并校验 AIC8800 固件，设置 `AIC8800_FIRMWARE_DIR=/opt/firmware/aic8800`。同步检查把固件与 `tg-xtask` 一起打包。标准库测试和静态检查在自托管主机上按同一清单验证固件，使用工作目录中的副本。更新固件时只需修改驱动清单，公共镜像及其派生镜像会随之更新。

### 1.1 工具链

基础镜像包含 Ubuntu 24.04、QEMU 11.1.1、四种架构的 musl C/C++ 交叉编译器、四种架构的用户态静态 QEMU、五种架构的系统模拟器（含 `qemu-system-riscv32`），以及 `rust-toolchain.toml` 指定的 Rust 工具链（含 `rust-src`）。额外安装四种架构的 musl Rust targets，供应用辅助程序使用；RV32 内核与 Starry 目标使用自定义 JSON target 和 `-Z build-std`，由 `rust-src` 构建，不额外安装 riscv32 rustup target。

Node 24.11.1 自带 npm 11，宿主 JDK 17 编译 Java 测试资产，`container/install-go.sh` 提供经 SHA256 校验的 Go 1.26.3。eBPF 使用 `bpf-linker 0.13.0`；HDL 的 Verilator、Icarus Verilog、Yosys 和 Bluespec 版本由 `apps/starry/hdl-lang/setup-hdl-toolchain.sh` 统一维护。

### 1.2 宿主依赖

文件系统与固件工具包括 `debugfs`、`fakeroot`、`sfdisk`、`mkimage`、`dtc` 和 `mtools`。镜像还提供 LLD、Git LFS、Python pip、压缩工具及音视频工具，应用预构建阶段不需要补装这些宿主软件。

容器任务要求 `TGOSKITS_PREBUILT_CONTAINER=1`。缺少宿主工具、Rust target 或 `bpf-linker` 时，预构建脚本返回错误并要求修复镜像，不尝试调用包管理器。直接运行在裸机上的任务保留原有准备路径；Node 的 `setup-node` 也仅用于裸机任务，容器使用预装版本。

其他系统和应用的 `npm ci`、Nix 开发环境和客户机安装流程仍按各自的配置运行。

### 1.3 Starry 离线环境

先构建公共镜像，再使用仓库根目录作为构建上下文。下面以 x86_64 为例，其他目标可将 `arch` 改成 `riscv64`、`aarch64` 或 `loongarch64`。

```bash
arch=x86_64
docker build -f container/starry/Dockerfile.deps --build-arg BASE_IMAGE=tgoskits-ci:base -t tgoskits-ci:starry-deps .
docker build -f container/starry/Dockerfile --build-arg BASE_IMAGE=tgoskits-ci:starry-deps --build-arg GUEST_ARCH="$arch" -t "tgoskits-ci:starry-$arch" .
docker run --rm --network none -v "$PWD:/workspace:ro" -v /workspace/target -v /workspace/.tgos \
  "tgoskits-ci:starry-$arch" cargo xtask starry test qemu --arch "$arch"
```

`TGOS_PREBUILT_ASSETS_DIR=/opt/starry` 让 `axbuild` 读取本地目录、校验磁盘并生成工作副本。`CARGO_NET_OFFLINE=true` 限制 Cargo 只使用预取依赖。修改下载资源时更新对应架构的 TOML 清单和校验值。修改软件包时同步更新 `packages.sh`，保留测试执行时的本地安装步骤。不要用在线下载掩盖缺失的资源。

## 2. 本地使用

Docker build context 为仓库根目录。`BUILD_JOBS` 控制 QEMU 和 HDL 源码构建的并行数，默认 4。

### 2.1 构建

在仓库根目录执行基础镜像构建，再用同一镜像作为 LVZ 的父镜像。

```bash
docker build -t tgoskits-ci:base -f container/Dockerfile .
docker build -t tgoskits-ci:axvisor-lvz -f container/Dockerfile.axvisor-lvz \
  --build-arg BASE_IMAGE=tgoskits-ci:base .
```

### 2.2 检查与运行

`check-env.sh` 在构建末尾执行工具检查、五种架构系统模拟器与 `rust-src` 校验，以及四架构 C/Rust 编译运行探针。可以断网重跑，确认固定环境完整。

镜像构建阶段先校验 `QEMU_VERSION` 对应的上游归档 `QEMU_SHA256`，解包后在 `/usr/local/lib/tgoskits/` 写入安装收据：`qemu.source.sha256`（源码 `hw/nvram/fw_cfg.c` 摘要）、`qemu.version`（实际安装版本）和 `qemu.sha256`（四架构 `qemu-system-*` 模拟器与 `share/qemu/opensbi-riscv64-generic-fw_dynamic.bin` 固件摘要）。`check-qemu.sh` 提供两种检查模式：

- **默认安装完整性模式**（`bash /usr/local/lib/tgoskits/check-qemu.sh`，`check-env.sh` 默认调用）：校验收据文件齐全、无符号链接篡改、`PATH` 命中 `/opt/qemu-<版本>/bin` 下的四架构系统模拟器、所有模拟器与 OpenSBI 固件摘要与收据逐行一致，且 `--version` 与收据版本一致。该模式不限制版本是否在热切换审查名单内，通用镜像可按需成对替换 `QEMU_VERSION` 和 `QEMU_SHA256` 构建。
- **热切换环境能力模式**（`bash /usr/local/lib/tgoskits/check-qemu.sh --require-warm-handoff`）：在通过上述全部安装完整性校验后，进一步要求收据中的 QEMU 版本、构建期 `hw/nvram/fw_cfg.c` 摘要及当前安装的 OpenSBI 固件摘要同时命中 `container/check-qemu.sh` 中 `WARM_HANDOFF_MATRIX` 的已审查组合。

普通升级只需在 `container/Dockerfile` 成对更新 `QEMU_VERSION` 与 `QEMU_SHA256`。若要让新版本通过 `--require-warm-handoff`，须重新核对 [fw_cfg 的同步 DMA 实现](https://github.com/qemu/qemu/blob/v11.1.1/hw/nvram/fw_cfg.c#L334-L465) 与同一上游发行包内的 `pc-bios/opensbi-riscv64-generic-fw_dynamic.bin`，再更新 `container/check-qemu.sh` 的 `WARM_HANDOFF_MATRIX`。脚本以基础镜像与构建期收据为信任边界，不自动下载或降级，也不检查具体用例的启动参数；需要该能力的调用方在其启动前置检查中显式调用 `--require-warm-handoff` 并独立校验启动参数。

```bash
docker run --rm --network none tgoskits-ci:base \
  bash /usr/local/lib/tgoskits/check-env.sh
docker run --rm --network none tgoskits-ci:base \
  bash /usr/local/lib/tgoskits/check-qemu.sh --require-warm-handoff
```

挂载源码后，通过项目任务入口运行对应目标；源码依赖下载仍需要网络。

```bash
docker run --rm -it -v "$PWD:/workspace" -w /workspace tgoskits-ci:base \
  cargo xtask starry app qemu -t ebpf/upb --arch x86_64
```

### 2.3 形式化验证

在仓库根目录构建 Linux x86_64 专用镜像。默认父镜像是已发布的 `ghcr.io/rcore-os/tgoskits-container:latest`，如需复用本地构建，在末尾的 `.` 前加 `--build-arg BASE_IMAGE=tgoskits-ci:base`。

```bash
image=tgoskits-ci:formal-verification
docker build -t "$image" -f container/formal-verification/Dockerfile .
```

也可以在 GitHub Actions 的 `Container Images` 中选择 `dev` 或 `main` 分支，指定 `target=formal-verification` 单独发布。发布后直接拉取，无需本地构建：

```bash
image=ghcr.io/rcore-os/tgoskits-container-formal-verification:latest
docker pull "$image"
```

任选上述一种方式准备 `image`。构建时已执行专用环境检查，拉取后可断网复查。运行证明时需要联网获取源码依赖。检查器会比对求解前后的 Git 提交和本地修改，因此普通仓库和 `git worktree` 都要让容器能读到 Git 元数据。链接工作树的 `.git` 文件通常指向仓库外的绝对路径，不能只把源码挂载到 `/workspace`。

```bash
docker run --rm --network none "$image" \
  bash /usr/local/lib/tgoskits/formal-verification/check-env.sh

repo=$(git rev-parse --show-toplevel)
common=$(git rev-parse --path-format=absolute --git-common-dir)
reports="$repo/target/formal-verification"
mkdir -p "$reports"
docker run --rm --user "$(id -u):$(id -g)" \
  -v "$repo:$repo:ro" -v "$common:$common:ro" -v "$reports:$reports" \
  -w "$repo" -e HOME=/tmp -e GIT_OPTIONAL_LOCKS=0 \
  -e CARGO_HOME=/tmp/cargo -e CARGO_TARGET_DIR=/tmp/target \
  "$image" bash -ec 'cargo xtask verify --all'
```

示例在原路径只读挂载源码和 Git 公共目录，用宿主用户身份读取工作树，避免修改 Git 的全局信任设置。`cargo xtask verify` 为每个包使用独立构建目录，并将报告写入挂载的 `target/formal-verification/`。使用无根 Podman 时，改用 `podman run --userns=keep-id` 保持用户映射。依赖缓存和编译目录随容器删除；宿主的 `target/formal-verification/` 保留各次运行的 `report.json` 和工具日志。

也可以用 `cargo xtask verify -p ax-memory-addr`、`-p ax-memory-set`、`-p rsext4` 或 `--since <ref>` 缩小范围。命令在任一必需证明缺失、验证未完成、源码变化或配置校验失败时返回非零。
