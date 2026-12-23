# CI 容器环境

`Dockerfile` 提供 ArceOS、StarryOS、AxVisor 及宿主检查使用的公共环境，不含形式化验证器。`Dockerfile.axvisor-lvz` 和 `formal-verification/Dockerfile` 分别从公共镜像派生，按需提供 LoongArch LVZ 模拟器或 Kani、Verus。完整发布条件见[容器发布说明](../docs/docs/ci/publishing/containers.md)。

## 1. 镜像准备

固定宿主依赖在 Dockerfile 构建时准备，源码依赖和客户机根文件系统仍由当前提交的构建配置决定。

### 1.1 工具链

基础镜像包含 Ubuntu 24.04、QEMU 11.1.1、四种架构的 musl C/C++ 交叉编译器、用户态静态 QEMU，以及 `rust-toolchain.toml` 指定的 Rust 工具链。额外安装四种架构的 musl Rust targets，供应用辅助程序使用。

Node 24.11.1 自带 npm 11，宿主 JDK 17 编译 Java 测试资产，`container/install-go.sh` 提供经 SHA256 校验的 Go 1.26.3。eBPF 使用 `bpf-linker 0.13.0`；HDL 的 Verilator、Icarus Verilog、Yosys 和 Bluespec 版本由 `apps/starry/hdl-lang/setup-hdl-toolchain.sh` 统一维护。

### 1.2 宿主依赖

文件系统与固件工具包括 `debugfs`、`fakeroot`、`sfdisk`、`mkimage`、`dtc` 和 `mtools`。镜像还提供 LLD、Git LFS、Python pip、压缩工具及音视频工具，应用预构建阶段不需要补装这些宿主软件。

容器任务要求 `TGOSKITS_PREBUILT_CONTAINER=1`。缺少宿主工具、Rust target 或 `bpf-linker` 时，预构建脚本返回错误并要求修复镜像，不尝试调用包管理器。直接运行在裸机上的任务保留原有准备路径；Node 的 `setup-node` 也仅用于裸机任务，容器使用预装版本。

`npm ci`、Nix devShell、客机根文件系统内的 `apk` 准备和客机安装测试继续使用当前源码或目标系统的依赖。它们不属于固定宿主环境，不预制到镜像中。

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

`check-env.sh` 在构建末尾执行工具检查和四架构 C/Rust 编译运行探针。可以断网重跑，确认固定环境完整。

```bash
docker run --rm --network none tgoskits-ci:base \
  bash /usr/local/lib/tgoskits/check-env.sh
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
  "$image" bash -ec '
    python3 scripts/test/check_kani.py -p ax-memory-addr
    python3 scripts/test/check_kani.py -p rsext4
    python3 scripts/test/check_verus.py -p ax-memory-set
  '
```

示例在原路径只读挂载源码和 Git 公共目录，用宿主用户身份读取工作树，避免修改 Git 的全局信任设置。使用无根 Podman 时，改用 `podman run --userns=keep-id` 保持用户映射。依赖缓存和编译目录随容器删除；宿主的 `target/formal-verification/` 保留各次运行的 `report.json` 和工具日志。

按包运行时只保留对应命令。脚本核对当次报告，成功时输出 `KANI_CHECK_PASSED` 或 `VERUS_CHECK_PASSED`；缺少必需证明、覆盖条件未满足或验证未完成时返回非零。
