---
sidebar_position: 1
sidebar_label: "容器发布"
---

# 容器发布

测试开始前，主持续集成根据当前提交选择镜像。优先按内容摘要复用已发布的镜像，缺少的镜像由 `container-prepare.yml` 恢复或构建。手动发布仍从 `container-publish.yml` 发起。

## 1. 输入与目标

`tools/ci/ci_images.py` 的 `IMAGES` 记录构建输入和父子关系。`image_tag()` 将输入文件内容、目标和父镜像摘要合并计算成 `inputs-<sha256>` 标签。`resolve()` 按依赖顺序查询镜像仓库。新增 Docker 构建输入时同步更新该清单。

### 1.1 自动触发

镜像输入相同的提交可以复用同一个摘要。下图表示父镜像变更后需要重新构建的范围。

```mermaid
flowchart TD
    base[公共工具链] --> lvz[AxVisor LVZ]
    base --> formal[形式化验证]
    base --> rv[riscv64]
    base --> arm[aarch64]
    base --> la[loongarch64]
    base --> x86[x86_64]
```

四架构 Starry 镜像分别从公共镜像构建。工具链由 `rust-toolchain.toml` 固定，项目的 `Cargo.lock` 不参与镜像版本计算。变更一个架构的磁盘清单仅更新对应的镜像。内核和测试程序从本次检出的源码构建。夜间应用、AxVisor 夜间测试和性能测试先解析测试矩阵。全部任务都直接运行在宿主机时跳过镜像查询。需要容器时按本次检出的版本查找镜像，定时运行缺少所需版本会报错。手动验证普通分支时可在本次运行内临时构建缺失的公共镜像。

普通开发分支推送时，如果基础镜像尚未发布，`reusable_archives()` 从本仓库同分支最近五次成功的 `ci.yml` 推送记录中查找临时镜像。来源提交必须是当前检出历史中的祖先，基础镜像的构建输入必须相同，且制品仍在一天的保留期内。查询失败或没有匹配记录时按原流程构建。

`load-container` 核对来源运行编号、压缩文件校验和与导入后的镜像标识，再为本次运行重新标记镜像。基础镜像恢复成功后，只复用同一来源且自身输入也未变的派生镜像。例如只修改一个架构的磁盘清单时，仅重建该架构的镜像。基础镜像恢复失败时，重新构建它和本次需要的派生镜像。拉取请求事件、主干发布、手动及夜间任务均不读取分支历史制品。

### 1.2 手动选择

在 `dev` 或 `main` 上使用 `workflow_dispatch` 刷新指定目标。保留 `base`、`axvisor-lvz`、`formal-verification`、`both`、`all`，默认 `both` 为公共镜像和 LVZ。选择 `starry` 刷新四个架构，也可指定单个 `starry-<arch>`。缺失的上游依赖会先构建。

## 2. 构建环境

派生镜像通过 `BASE_IMAGE` 接收父镜像，工具版本和安装路径由各自的 Dockerfile 控制。

### 2.1 base 镜像

`tools/containers/Dockerfile` 基于 `ubuntu:24.04`，安装构建工具、用户态 QEMU、文件系统工具及交叉编译环境，按成对指定的 `QEMU_VERSION` 与 `QEMU_SHA256` 校验并构建系统模拟器，并在 `/usr/local/lib/tgoskits/` 记录构建期安装收据（`qemu.version`、`qemu.source.sha256`、`qemu.sha256`）。Rust 工具链通过复制进镜像的 `rust-toolchain.toml` 准备，相关路径加入 `PATH`。

公共镜像根据 `drivers/net/aic8800/firmware.sha256` 预装 AIC8800 固件。自托管的标准库测试从同次运行的 `tg-xtask` 制品恢复固件，核对文件摘要后设置 `AIC8800_FIRMWARE_DIR`。缺失或损坏会在启动测试前报错。

镜像还准备 Node 24/npm 11、宿主 JDK 17、Go 1.26.3、Python pip、`mkimage/dtc`、`sfdisk`、`mtools`、LLD、Git LFS 和音视频工具。四种架构的 musl Rust target 与 `bpf-linker 0.13.0` 在构建时安装；HDL 工具版本复用 `setup-hdl-toolchain.sh` 的固定定义，Dockerfile 负责系统依赖。Go 的版本与校验和由 `tools/containers/install-go.sh` 维护，裸机应用准备也复用该入口。

`tools/containers/check-env.sh` 在镜像构建末尾先调用 `tools/containers/check-qemu.sh` 校验 QEMU 安装收据、实际 `PATH` 命中、四架构模拟器及 OpenSBI 固件摘要和版本输出，再检查其余命令版本并交叉编译、运行四种架构的 C 与 Rust 程序。默认模式只校验安装完整性，不限制版本是否进入热切换审查名单；需要热切换环境能力时显式执行 `bash /usr/local/lib/tgoskits/check-qemu.sh --require-warm-handoff`，要求版本、源码 `hw/nvram/fw_cfg.c` 摘要和 OpenSBI 固件同时命中 `tools/containers/check-qemu.sh` 内的 `WARM_HANDOFF_MATRIX`。该检查不下载或安装软件，也可在镜像构建后断网重跑。`TGOSKITS_PREBUILT_CONTAINER=1` 标识已准备的宿主环境，供后续消费者将缺失工具视为镜像错误。

镜像名为 `ghcr.io/<repository>-container`，其中 repository 被转换为小写。主仓与 fork 使用各自的仓库命名空间，不把 fork 的镜像自动发布到主仓名下。

### 2.2 LVZ 派生镜像

`tools/containers/Dockerfile.axvisor-lvz` 通过 `BASE_IMAGE` 继承 base 镜像，并按固定的 `QEMU_LVZ_REF` 构建 LoongArch LVZ 模拟器。`AXBUILD_QEMU_SYSTEM_LOONGARCH64` 指向 `/opt/qemu-lvz/bin/qemu-system-loongarch64`，构建参数包含 `--disable-kvm`。

### 2.3 形式化验证镜像

`tools/containers/formal-verification/Dockerfile` 为 Linux x86_64 安装 Verus 0.2026.12.20.7c69201（Z3 4.16.0、Rust 1.100.1）。构建时先校验发行包的 SHA256，再将 `/opt/verification` 下的工具加入 `PATH`，执行同目录的 `check-env.sh` 检查版本和命令入口。

主仓发布为 `ghcr.io/rcore-os/tgoskits-container-formal-verification:latest`。本地构建、拉取、挂载仓库和按包验证的命令见[容器使用说明](https://github.com/rcore-os/tgoskits/blob/dev/tools/containers/README.md#23-形式化验证)。公共镜像不安装验证器，普通 `cargo xtask test`、`cargo xtask clippy` 和 `no_std` 构建不依赖求解器。日常 CI 不拉取专用镜像，也不运行证明。若将来接入，应先评估耗时，并复用现有增量选择机制。

### 2.4 Starry 预装测试镜像

`GUEST_ARCH` 决定最终镜像使用哪份磁盘和软件包。构建时校验压缩包摘要和 LTP 版本，提取交叉编译所需的目录，使用客户机自己的包管理器和签名密钥验证软件源及依赖。x86_64 和 LoongArch64 还预置 `ostool` 所需的 UEFI 固件。

`TGOS_PREBUILT_ASSETS_DIR` 启用本地资源目录。运行时校验磁盘副本，依据当前提交注入启动程序和测试文件。仓库清单、磁盘或软件包缺失应修复对应镜像。先前制品仍可通过内容摘要取回。

## 3. 发布链路

`ci.yml` 为公共镜像、Starry、LVZ 和形式化验证分别建立依赖。需要使用同一父镜像的任务可以并行执行。主流程在 `Plan CI` 中一次性计算所需镜像。普通分支和拉取请求只检查测试矩阵中 `container_image` 指定的镜像、直接修改了构建输入的镜像和它们的父镜像。推送到 `dev`、`main` 时检查全部镜像，补齐缺失版本。

### 3.1 正式镜像

只有 `dev` 和 `main` 的发布任务获得软件包写入权限。`publish-container` 在推送成功后把内容摘要交给后续任务。分支标签和 `latest` 供手工使用，测试固定到 `@sha256`。Starry 复用公共镜像仓库，分支标签和最新标签使用各自的前缀，例如 `starry-x86_64-dev`、`starry-x86_64-latest`。这样可以沿用现有的公开读取权限。

### 3.2 临时镜像

普通分支和拉取请求仅在本次运行内传递镜像。构建任务导出压缩归档、摘要和镜像标识。`load-container` 下载同次运行的制品，校验并加载后启动容器。临时镜像随托管运行器销毁，工作流制品保留一天。缺少镜像或校验失败会阻止对应测试执行。

### 3.3 测试时的依赖获取

已发布的镜像按摘要直接用作任务容器。本次运行生成的镜像通过制品传递后用 `docker run` 启动。两条路径都要求预装目录包含资源清单。四架构 Starry 功能测试和内核测试顺序执行，共用同一容器的 Cargo 缓存。缺失的 Rust 依赖由 Cargo 联网获取，测试结束后检查 `Cargo.lock` 未被改写。
