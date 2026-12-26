---
sidebar_position: 1
sidebar_label: "容器发布"
---

# 容器发布

`.github/workflows/container-publish.yml` 发布日常 CI 使用的 base 和 AxVisor LVZ 镜像，以及按需使用的形式化验证镜像。工作流负责选择目标、配置 Buildx 和登录 GHCR，`.github/actions/publish-container/action.yml` 负责单个镜像的名称规范化、标签生成、构建及推送。

## 1. 输入与目标

容器发布有独立的触发路径和发布条件。自动发布时，base 的输入变化也会选择依赖它的 LVZ 镜像，使派生环境同步取得新的工具链。

### 1.1 自动触发

推送到 `main` 或 `dev` 且变更匹配下表路径时，`Detect changed image inputs` 使用本地 Git 差异生成 `base`、`axvisor` 和 `formal` 三个标志。`Resolve publish targets` 合并各项命中的目标。

| 变更路径 | 发布目标 |
| --- | --- |
| `tools/containers/Dockerfile`、`tools/containers/*.sh` | base、LVZ |
| `apps/starry/hdl-lang/setup-hdl-toolchain.sh`、`rust-toolchain.toml` | base、LVZ |
| 发布工作流或 `publish-container` action | base、LVZ |
| `tools/containers/Dockerfile.axvisor-lvz` | 仅 LVZ |
| `tools/containers/formal-verification/**` | 仅形式化验证镜像 |

`tools/containers/*.sh` 只匹配顶层脚本。验证器的安装与检查都放在 `tools/containers/formal-verification/` 下，升级验证器不会重建 base 和 LVZ。反过来，只有 base 变化时也不会发布形式化验证镜像。新增准备脚本时，需要同时登记工作流触发路径和所属镜像的过滤器。

### 1.2 手动选择

`workflow_dispatch` 的 `target` 可选 `base`、`axvisor-lvz` 或 `formal-verification` 单独发布。默认值 `both` 仍只发布 base 和 LVZ；选择 `all` 才会手动发布全部三个镜像。目标解析仍要求当前 ref 名称为 `main` 或 `dev`；其他分支的 `any` 为 `false`，跳过 Buildx、登录和推送。

## 2. 构建环境

两个派生镜像分别通过 `BASE_IMAGE` 继承公共环境，彼此没有依赖。镜像版本、编译选项和安装路径由各自的 Dockerfile 固定，不能从 `ubuntu-latest` 这一宿主标签推断容器内部内容。

### 2.1 base 镜像

`tools/containers/Dockerfile` 基于 `ubuntu:24.04`，安装构建工具、用户态 QEMU、文件系统工具及交叉编译环境，按成对指定的 `QEMU_VERSION` 与 `QEMU_SHA256` 校验并构建系统模拟器，并在 `/usr/local/lib/tgoskits/` 记录构建期安装收据（`qemu.version`、`qemu.source.sha256`、`qemu.sha256`）。Rust 工具链通过复制进镜像的 `rust-toolchain.toml` 准备，相关路径加入 `PATH`。

镜像还准备 Node 24/npm 11、宿主 JDK 17、Go 1.26.3、Python pip、`mkimage/dtc`、`sfdisk`、`mtools`、LLD、Git LFS 和音视频工具。四种架构的 musl Rust target 与 `bpf-linker 0.13.0` 在构建时安装；HDL 工具版本复用 `setup-hdl-toolchain.sh` 的固定定义，Dockerfile 负责系统依赖。Go 的版本与校验和由 `tools/containers/install-go.sh` 维护，裸机应用准备也复用该入口。

`tools/containers/check-env.sh` 在镜像构建末尾先调用 `tools/containers/check-qemu.sh` 校验 QEMU 安装收据、实际 `PATH` 命中、四架构模拟器及 OpenSBI 固件摘要和版本输出，再检查其余命令版本并交叉编译、运行四种架构的 C 与 Rust 程序。默认模式只校验安装完整性，不限制版本是否进入热切换审查名单；需要热切换环境能力时显式执行 `bash /usr/local/lib/tgoskits/check-qemu.sh --require-warm-handoff`，要求版本、源码 `hw/nvram/fw_cfg.c` 摘要和 OpenSBI 固件同时命中 `tools/containers/check-qemu.sh` 内的 `WARM_HANDOFF_MATRIX`。该检查不下载或安装软件，也可在镜像构建后断网重跑。`TGOSKITS_PREBUILT_CONTAINER=1` 标识已准备的宿主环境，供后续消费者将缺失工具视为镜像错误。

镜像名为 `ghcr.io/<repository>-container`，其中 repository 被转换为小写。主仓与 fork 使用各自的仓库命名空间，不把 fork 的镜像自动发布到主仓名下。

### 2.2 LVZ 派生镜像

`tools/containers/Dockerfile.axvisor-lvz` 通过 `BASE_IMAGE` 继承 base 镜像，并按固定的 `QEMU_LVZ_REF` 构建 LoongArch LVZ 模拟器。`AXBUILD_QEMU_SYSTEM_LOONGARCH64` 指向 `/opt/qemu-lvz/bin/qemu-system-loongarch64`，构建参数包含 `--disable-kvm`。

### 2.3 形式化验证镜像

`tools/containers/formal-verification/Dockerfile` 为 Linux x86_64 安装 Verus 0.2026.12.20.7c69201（Z3 4.16.0、Rust 1.100.1）。构建时先校验发行包的 SHA256，再将 `/opt/verification` 下的工具加入 `PATH`，执行同目录的 `check-env.sh` 检查版本和命令入口。

主仓发布为 `ghcr.io/rcore-os/tgoskits-container-formal-verification:latest`。本地构建、拉取、挂载仓库和按包验证的命令见[容器使用说明](https://github.com/rcore-os/tgoskits/blob/dev/container/README.md#23-形式化验证)。公共镜像不安装验证器，普通 `cargo xtask test`、`cargo xtask clippy` 和 `no_std` 构建不依赖求解器。日常 CI 不拉取专用镜像，也不运行证明。若将来接入，应先评估耗时，并复用现有增量选择机制。

## 3. 发布链路

整个工作流使用一个 `ubuntu-latest` job。本次同时发布 base 和派生镜像时，先完成 base 推送，再把 action 输出的 `image_ref` 传给派生镜像的 `BASE_IMAGE`。该引用固定到本次构建的 digest；base 发布失败时不继续。未选择 base 时，派生镜像使用当前仓库已发布的 base `latest`。

### 3.1 构建和推送

`publish` job 的执行关系如下，条件判断只选择需要运行的步骤，不创建额外 runner。

```mermaid
flowchart TD
    checkout[Checkout] --> select[解析镜像目标]
    select --> any{存在发布目标?}
    any -->|否| stop[结束准备 job]
    any -->|是| buildx[配置 Buildx 并登录 GHCR]
    buildx --> base[按需构建并推送 base]
    base --> lvz[按需构建并推送 LVZ]
    lvz --> formal[按需构建并推送形式化验证镜像]
```

composite action 使用仓库根目录作为 Docker build context，调用 `docker/build-push-action` 并设置 `push=true`。这是真实发布，不是 dry-run；主 CI 的 `cargo publish --dry-run` 与该动作无关。

### 3.2 标签与缓存

`docker/metadata-action` 配置 `latest` 标签以及 tag 事件对应的 ref 标签。不过当前工作流的自动入口不是 tag push，手动分支也受目标解析限制，不能把 composite 中的 tag 规则当成已启用的镜像版本发布流程。

构建缓存使用 GHA backend，三个独立的 scope 分别为 `container`、`container-axvisor-lvz` 和 `container-formal-verification`，写入使用 `mode=max`。这是 Docker 构建层缓存，不是 Rust cache，也不是 `tg-xtask-bin` artifact。

### 3.3 权限与一致性

工作流声明 `contents: read`、`packages: write`，通过 `github.actor` 和 `GITHUB_TOKEN` 登录 GHCR。名称规范化只处理大小写，不验证仓库是否已经授权发布或消费该镜像。

concurrency group 按 ref 区分，设置 `cancel-in-progress=false`。`main` 和 `dev` 可以分别运行，但两者生成相同的仓库镜像名和 `latest` 标签，因此 ref 隔离不等于镜像标签隔离。

主 CI 直接消费镜像标签，没有等待容器工作流的 `needs` 或 digest 绑定。镜像变更的发布结果、镜像身份和使用它的测试结果是三个独立事实；镜像构建失败不会自动把另一个已经开始的 CI run 变成失败。
