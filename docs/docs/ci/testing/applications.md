---
sidebar_position: 6
sidebar_label: "应用验证"
---

# 应用验证

`tgoskits-starry-apps` 执行 `scripts/jenkins/checks/apps/starry/` 中的应用检查，独立于日常系统检查和性能测量。

## 1. 事件与选择

`matrix.apps_plan()` 区分定时全量和手动指定范围。

### 1.1 定时运行

北京时间 02:00 运行四个架构的应用 smoke、四个架构的并发压力测试、NixOS、完整 Clippy 和 linux-perf 下载恢复测试。`apps/.ignore` 排除了 stress 目录，`stress.toml` 通过 `-t stress/system-concurrency` 单独执行。

### 1.2 手动运行

在 Jenkins 的 Build with Parameters 中使用 `APPS` 和 `ARCHES`，多个值用逗号分隔。留空运行默认应用和 NixOS。完整 Clippy 需要勾选 `RUN_CLIPPY_ALL`。定时专用检查可通过本地 `cargo xtask ci test --manifest apps/starry/stress.toml` 单独验证。

## 2. 检查内容

测试输出按检查 ID 归档，查看单项结果时同时核对目标架构。

### 2.1 应用 smoke

四个架构分别调用任务工具的应用入口，`--all` 由应用运行器展开，而不是由 GitHub 工作流逐个枚举应用。

| 架构 | 矩阵命令 | 环境 |
| --- | --- | --- |
| x86_64 | `cargo xtask starry app qemu --all --arch x86_64` | 标准镜像 |
| AArch64 | `cargo xtask starry app qemu --all --arch aarch64` | 标准镜像 |
| RISC-V | `cargo xtask starry app qemu --all --arch riscv64` | 标准镜像 |
| LoongArch | `cargo xtask starry app qemu --all --arch loongarch64` | 标准镜像 |

这些行在 `qemu.toml` 中声明 `apk_region=us`。应用检查的结果不能替代主 CI 的系统套件、板卡测试或软件包发布结果。

`--all` 按顺序运行当前架构下的应用。某个应用构建、准备或运行失败时，记录应用名和完整错误链，继续运行后续应用，最后汇总成功、失败以及能力不足而跳过的数量；任何实际失败都会使该架构命令非零退出。全部应用均因能力不足而跳过时也不会报告成功。显式指定 `-t <应用>` 时直接返回该应用的结果。

当前自动验收暂时排除以下已知失败项，保留应用代码与手动完整入口：

| 应用 | 自动执行范围 | 排除原因与记录 |
| --- | --- | --- |
| `nix`（x86_64/AArch64） | `test_nix.sh --ci` 保留预装检查、无沙箱、nixpkgs | 沙箱阶段依赖未完成的 UID/GID 映射；显式 `NIX_SANDBOX_TEST_SKIPPED`，汇总 3 通过、1 跳过 |
| `py-sci2`（x86_64/AArch64） | `run-pysci2.sh --ci` 保留七个模块 | Matplotlib/Statsmodels 受 NumPy 多维索引异常影响；显式两项跳过，成功为 `7/7`，跳过不计通过 |
| `web-browser-firefox` | 通过 `apps/.ignore` 移出默认发现，显式 `-t` 可选 | 导航后渲染观察超时；不进入批次，不计为通过 |

Nix 和 py-sci2 的客户机脚本不带 `--ci` 时仍执行完整检查。恢复自动验收前，须分别
验证映射语义、原两科学计算模块及 Firefox 完整渲染判定。单独 NixOS Stage-2、
其他科学计算模块和已修复的基本功能测试继续保留。

### 2.2 NixOS 与 Clippy

`nixos.toml` 声明专用镜像。Jenkins 在受管理的 Nix 容器中运行 x86_64 用例。本地执行这条命令需要已安装 Nix。完整 Clippy 使用 `cargo xtask clippy --all`，与日常增量检查独立。
