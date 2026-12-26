# ArceOS

[English](README.md) | 中文

ArceOS 是集成在 TGOSKits 根工作区 `kernels/arceos` 下的组件化 Unikernel。Cargo 工作区、依赖锁定和 `cargo xtask` 入口都由仓库根目录维护，因此构建、运行与验证命令应在 TGOSKits 检出目录的根执行。

## 1. 工作区定位

应用提供一个库函数，平台负责启动硬件并把应用交给内核。板卡工程可以只依赖 `arceos`，从 `arceos::platform` 取得平台接口和实现宏。StarryOS 和 Axvisor 分别使用自己的内核库，三个内核复用公共组件。

### 1.1 源码目录

下列路径从仓库根目录算起。

| 目录 | 职责 |
| --- | --- |
| `kernels/arceos/src` | 内核入口和面向平台的公开接口 |
| `apps/arceos` | 提供 `run` 函数的 Rust 应用库和 C 应用 |
| `platforms/examples/axplat-dyn/arceos` | 选择应用、提供可执行入口和板卡配置 |
| `platforms/examples/static` | 独立的静态平台，演示自带处理器实现和复用内置实现两种方式 |
| `components/ax-runtime` | 内存、调度、中断和设备初始化顺序 |
| `compat` | Rust 标准库及 C 接口适配 |

### 1.2 能力选择

默认配置保留启动、分配器、任务调度、中断和时钟。按需启用 `builtin-arch`、`paging`、`smp`、`drivers`、`fs` 或 `net`。具体依赖关系见[内核清单](Cargo.toml)。接入方式见[平台契约](../../docs/docs/architecture/platform/contract.md)。

## 2. 快速开始

最短路径是在仓库根目录运行 ArceOS Hello World。目标架构可以和默认值不同，以下示例使用 AArch64。

### 2.1 构建与运行

以下命令都从 TGOSKits 根目录执行。`--package` 选择根工作区中的 ArceOS 应用包，`--arch` 选择目标架构；`build` 生成内核 ELF，`qemu` 在构建后按对应板级配置启动 QEMU。

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits

cargo xtask arceos build --package arceos-helloworld --arch aarch64
cargo xtask arceos qemu --package arceos-helloworld --arch aarch64
```

需要交互式 Shell 时，把包名改为 `arceos-shell`。QEMU、板卡和构建配置的完整选择方式见 [ArceOS 构建概览](../../docs/docs/build/arceos/overview.md) 与 [命令索引](../../docs/docs/build/commands.md)。

### 2.2 验证入口

修改 Rust 包后使用根目录任务工具选择受影响范围：

```bash
cargo xtask clippy --package <PACKAGE>
cargo xtask test
cargo xtask arceos test qemu --arch aarch64
```

`cargo xtask test` 运行标准库测试白名单中当前登记的包；改动提交后可用 `cargo xtask test --since <REF>` 选择受影响包。涉及真实启动、设备或系统调用路径时，再按变更选择对应 QEMU 或板卡用例。

## 3. 文档与上游

ArceOS 架构说明由 TGOSKits 文档站点维护，英文模块说明位于 `doc/README.md`。

- [ArceOS 架构](../../docs/docs/architecture/arceos/overview.md)
- [ArceOS 构建概览](../../docs/docs/build/arceos/overview.md)
- [ArceOS 模块说明](./doc/README.md)
- [上游项目](https://github.com/arceos-org/arceos)

## 4. 许可证

ArceOS 采用 Apache License 2.0。详情见 [LICENSE](./LICENSE)。
