<h1 align="center">rsext4</h1>

<p align="center">A lightweight ext4 file system</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/rsext4.svg)](https://crates.io/crates/rsext4)
[![Docs.rs](https://docs.rs/rsext4/badge.svg)](https://docs.rs/rsext4)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文

# 介绍

`rsext4` 提供了 A lightweight ext4 file system。它是 TGOSKits 组件集合的一部分，可用于集成 ArceOS、AxVisor 及相关底层系统软件的 Rust 项目。

## 快速开始

### 添加依赖

在 `Cargo.toml` 中加入：

```toml
[dependencies]
rsext4 = "0.3.0"
```

### 检查与测试

```bash
# 进入 crate 目录
cd components/fs/rsext4

# 代码格式化
cargo fmt --all

# 运行 clippy
cargo clippy --all-targets --all-features

# 运行测试
cargo test --all-features

# 生成文档
cargo doc --no-deps
```

## 集成方式

### 同步能力接入

`rsext4` 仅依赖非递归独占互斥，不要求后端一定睡眠，也不要求优先级继承或中断安全。组件使用 `rsext4::sync::mutex::Mutex`；最终程序必须为该接口绑定一个 provider。启用 feature 的依赖会由 Cargo 合并，但 rsext4 只重导出自己的 mutex 能力，不会暴露其他依赖额外启用的锁族。

| 项目 | rsext4 的要求 |
| --- | --- |
| 最低能力 | 独占互斥、成功获取的 Acquire 语义、释放的 Release 语义、try 获取不等待、每次成功获取配对释放 |
| 调用上下文 | reader 的 `try_get` 可从不允许等待的上下文调用；写入/快照等锁持有者路径须能完成其锁内工作 |
| 锁内操作 | 修改路径可能扩容、分配或释放内存、遍历或复制整个 inode `BTreeMap` |
| 失败回退 | `try_get` 只尝试一次；竞争、事务暂停、inode 不可见或缓存未命中均回退到序列化的文件系统路径 |
| 实现者责任 | 证明锁策略与分配器、阻塞回调、锁顺序、中断重入、持有者进度及最大关中断时间兼容 |

普通 `Mutex` 允许调用者等待，不表示其内部 provider 必须睡眠。若分配器可能睡眠，不得在不允许睡眠的锁中保护这些写者路径；单核中高优先级自旋可能饿死锁持有者。仅在分配不会阻塞、没有重入、持有者可继续运行且关中断延迟可接受时，才可由实现者选择保存 IRQ 状态的锁。rsext4 不额外绑定 `SpinOps` 或 `ContextOps`。

- **可以选 IRQ-save mutex**：已证明分配器在这些调用点不阻塞、锁内无中断重入、单核上的持有者不会被锁等待者饿死，并且测得的关中断最长时间可接受。实现须自行成对保存、恢复进入前的 IRQ 状态。
- **必须拒绝该后端**：inode map 增长可能睡眠而候选锁禁止睡眠；或者单核高优先级任务自旋等待低优先级持有者，使持有者无法恢复运行。更换成 IRQ-save 锁不能消除阻塞分配或过长关中断的风险。

使用 `lock_api` 0.5 后端时，只需为 rsext4 开启 `lock-api` 并绑定一种 mutex：

```toml
[dependencies]
rsext4 = { version = "0.10", features = ["lock-api"] }
```

```rust
// SAFETY: This backend's blocking and critical-section behavior is valid for
// every rsext4 mutex caller, including map allocation and snapshot copying.
rsext4::sync::bind_mutex!(unsafe crate::kernel::Rsext4RawMutex);
```

在最终程序中只调用一次 `bind_mutex!`。其他依赖重导出同一个 mutex 接口时共享该绑定；若另一个组件还需要 spin 或 rwlock，再由它自己的接口单独绑定所需锁族。若现有 raw mutex 不能证明这些路径安全，就不能仅因它实现了 `RawMutex` 而绑定。类型检查验证 trait 形状；调度、分配、IRQ 与重入约束仍由 provider 实现者审查。

### 独立裸机复现

`fixtures/lock-provider` 是独立 Cargo workspace，不依赖 `ax-std` 或其他 runtime/business crate。它自带 RISC-V 启动汇编、链接脚本、BSS 初始化、静态 bump allocator、UART 输出和 QEMU test-exit；所有 backend 共用真实内存盘格式化、mount、创建 inode、按 inode number 读取并核对内容的流程。

```bash
cd components/fs/rsext4/fixtures/lock-provider
# QEMU virt / 0x80200000 / 单 hart：分别执行 0.5 spin、IRQ-save 与原生 MutexOps
sh run-riscv-qemu.sh lock-api-spin
sh run-riscv-qemu.sh lock-api-irqsave
sh run-riscv-qemu.sh native-provider
```

脚本执行最终链接构建，并以 30 秒为默认上限运行 QEMU；只有 QEMU 成功退出且输出挂载/inode 读取成功标记才算成功。可用 `QEMU_TIMEOUT_SECONDS` 调整时限、用 `CARGO_TARGET_DIR` 指定 Cargo 输出目录：

```bash
CARGO_TARGET_DIR=/tmp/rsext4-fixture-target QEMU_TIMEOUT_SECONDS=60 \
  sh run-riscv-qemu.sh lock-api-spin
```

`unbound-link-api` 变体不生成 provider，但保留同一 rsext4 文件系统调用路径；应在最终链接时报未解析的 mutex 接口，而不是依赖 runtime provider：

```bash
RUSTFLAGS="-C link-arg=-T$PWD/linker-riscv64.ld -C link-arg=--gc-sections -C relocation-model=static" \
  cargo build --release --target riscv64gc-unknown-none-elf \
  --no-default-features --features unbound-link-api
```

另外提供 host 同业务路径的阻塞 mutex 适配：每把锁的 `RawMutex` 对象只有一个 `AtomicBool`，`Mutex`/`Condvar` 等待门在全局对象中共享，不塞入内联锁存储；编译期检查该对象的大小和对齐符合 `MutexStorage`。它不能证明裸机 IRQ 行为。也提供原问题要求的 x86_64 最终链接入口：

```bash
cargo run --manifest-path components/fs/rsext4/fixtures/lock-provider/Cargo.toml \
  --release --no-default-features --features host-blocking
RUSTFLAGS="-C link-arg=-T$PWD/linker-x86_64.ld -C link-arg=--gc-sections -C relocation-model=static" \
  cargo build --release --target x86_64-unknown-none \
  --no-default-features --features lock-api-spin
```

成功运行标记为 `RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED`。自带启动避免依赖 ArceOS runtime provider，从而可独立验证缺失绑定和显式绑定。当前没有运行这些命令；挂载、最终链接与运行结果仍需验收者实际取得，不能据源码或命令定义宣称通过。

### 示例

```rust
use rsext4 as _;

fn main() {
    // 在这里将 `rsext4` 集成到你的项目中。
}
```

### 文档

生成并查看 API 文档：

```bash
cargo doc --no-deps --open
```

在线文档：[docs.rs/rsext4](https://docs.rs/rsext4)

# 贡献

1. Fork 仓库并创建分支
2. 在本地运行格式化与检查
3. 运行与该 crate 相关的测试
4. 提交 PR 并确保 CI 通过

# 许可证

本项目采用 Apache License 2.0 许可证。详情见 [LICENSE](./LICENSE)。
