---
sidebar_position: 5
sidebar_label: "应用运行"
---

# Starry 应用运行

先按架构查找应用，再选择启动方式。下列 `--list` 与 `--plan` 只读取声明，不运行准备脚本或租用设备。

```bash
cargo xtask app qemu --os starry --arch riscv64 --list
cargo xtask app qemu --os starry --arch riscv64 --app git --plan --json
cargo xtask app qemu --os starry --arch riscv64 --app git
cargo xtask app qemu --os starry --arch x86_64 --app apache --variant debug/accept-mutex --plan
cargo xtask app qemu --os starry --arch x86_64 --all
cargo xtask app board --os starry --board orangepi-5-plus --app aka-rk3588 --plan
```

## 1. 怎样添加应用

在 `apps/starry/<相对 ID>/` 下放置真实运行配置及相应的构建、准备和判定文件。`qemu-<arch>.toml` 决定支持的架构；板端按 `board-<board>.toml` 与 `init.sh` 识别。两种配置可以共存，例如 `linux-perf`。构建沿用就近解析的配置。嵌套应用保留相对路径；`apache/qemu/debug` 这样的运行变体复用父应用准备，不另占一次常规冒烟。

仅有 `prebuild.sh` 不构成应用。普通应用不需要中央登记；`app.toml` 只写例外。以下两个字段可按需单独使用：

```toml
automatic = false  # 可显式启动，不进入常规 --all
requires = ["nix"] # 仍须明确提供相应能力
```

目录级限制适用于子树，叶子例外放在应用旁。显式 `--app` 不会自动提供缺失的能力；例如 NixOS 需要 `--cap nix` 和可用的 Nix 环境。`--all` 只运行所选架构的常规应用，不包含 `tests/benchmarks/starry/`。两端性能测量用 `cargo xtask benchmark`，由独立工作流配对。

## 2. 准备在哪里运行

| 输入 | 执行位置和结果 |
| --- | --- |
| `git/prebuild.sh` | 宿主把 `git-test.sh` 安装进隔离 overlay，再注入本次运行的镜像副本 |
| `qemu/grep/c/prebuild.sh`、Rust 子项目准备脚本 | 目标 Alpine 中准备工具或库，不作为宿主程序执行 |
| `host-prebuild.sh` | 仅在对应的宿主构建阶段运行 |
| `init.sh` | 板端初始化，不在宿主执行；默认复用板卡会话文件 |

准备失败不能继续启动。`git` 正常运行后应观察到 `GIT_TEST_PASSED`，不是只看到 shell。需要自有镜像、外部 SDK、手工同步或交互的流程不能由文件名猜测。`--linux-stage` 会写入板卡 Linux 文件系统，只有明确需要时才用。

以下旧 OS 入口作为兼容和专有诊断保留一个发布周期。常规用法请使用上面的统一入口。

## 3. 兼容入口：App List

`app list` 只读取应用目录和能力声明，不触发构建或运行。

```bash
cargo xtask starry app list [--kind qemu|board]
```

列出 `apps/starry/` 下发现的应用。`--kind qemu|board` 按类型过滤。输出包含应用名、类型、所需能力。

## 4. 兼容入口：App QEMU

`app qemu` 选择一个或多个 QEMU 应用，并复用测试资产管线准备 rootfs 内容。

```bash
cargo xtask starry app qemu [options]
```

常用参数如下。

| 参数 | 说明 |
|------|------|
| `--all` | 运行所有匹配（经能力过滤后的）QEMU 应用 |
| `-t/--test-case <CASE>` | 选择 `apps/starry/<CASE>` 单个应用；`benchmark/<CASE>` 仍可用于单端 smoke、长跑或协议诊断，常规测量使用 `cargo xtask benchmark --os starry --test <name>` |
| `--cap <CAP>`（可重复） | 声明可用能力，如 `--cap board:OrangePi-5-Plus` |
| `--arch <ARCH>` | 覆盖架构 |
| `--qemu-config <PATH>` | 覆盖 QEMU 配置 |
| `--debug` | debug 构建 |

`--all` 与 `-t` 互斥，且不包含 `tests/benchmarks/starry/` 下的 nightly 性能用例。每个选中的应用使用其目录内的 `qemu-{arch}.toml` 和按上面的 QEMU 就近规则解析的构建配置，复用 StarryOS 测试的资产准备流程（rootfs 注入、ELF 依赖同步、Grouped runner 生成）。

`pip` 应用的 `prebuild.sh` 从安装 Python 的同一份 Alpine 根目录复制 `libexpat.so.1`，供 `ensurepip` 导入 `pyexpat` 时使用。运行 `cargo xtask starry app qemu -t pip --arch x86_64`，看到 `STARRY_PIP_STAGE_3: venv-pip OK` 即表示默认虚拟环境已创建，且其中的 pip 可以启动。

## 5. 兼容入口：App Board

`app board` 选择单个板端应用，并通过 ostool-server 完成部署和运行。

```bash
cargo xtask starry app board -t <CASE> [options]
```

常用参数如下。

| 参数 | 说明 |
|------|------|
| `-t/--test-case <CASE>`（必需） | 选择 `apps/starry/<CASE>` 板端应用；`benchmark/<CASE>` 仍可用于单端 smoke、长跑或协议诊断，常规测量使用 `cargo xtask benchmark --os starry --test <name>` |
| `--board-config <PATH>` | 板卡配置路径 |
| `-b/--board-type <TYPE>` | 板卡类型 |
| `--server <HOST>` `--port <PORT>` | ostool-server 地址 |
| `--debug` | debug 构建 |
| `--linux-stage` | 先把应用资产同步到板卡 Linux rootfs，再重启进入 Starry |

每个板端应用目录包含 `init.sh` 启动脚本（定义板卡上执行的命令）以及自动发现的 `board-*.toml` 和只按 `build-{target}.toml` 解析的构建配置，无需手动指定所有配置路径。

## 6. 兼容入口示例

以下示例覆盖应用发现、QEMU 应用运行和板端应用运行。

```bash
# 列出所有应用
cargo xtask starry app list

# 只看 QEMU 应用
cargo xtask starry app list --kind qemu

# 运行所有匹配的 QEMU 应用（带能力过滤）
cargo xtask starry app qemu --all --cap board:OrangePi-5-Plus

# 运行单个应用
cargo xtask starry app qemu -t qemu/dual-net

# 在 x86_64 QEMU 来宾中自编译 Starry
cargo xtask starry app qemu -t selfhost/selfhost-full-kernel --arch x86_64

# 板端应用
cargo xtask starry app board -t my-board-app -b OrangePi-5-Plus
```

自编译应用需要独立的持久化 rootfs、KVM 和较长运行时间，完整环境与验证边界见
[Starry 自编译](./self-compilation)。
