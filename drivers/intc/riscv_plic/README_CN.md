<h1 align="center">ax-riscv-plic</h1>

<p align="center">RISC-V platform-level interrupt controller (PLIC) register definitions and basic operations</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/ax-riscv-plic.svg)](https://crates.io/crates/ax-riscv-plic)
[![Docs.rs](https://docs.rs/ax-riscv-plic/badge.svg)](https://docs.rs/ax-riscv-plic)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文

# 介绍

`ax-riscv-plic` 提供 RISC-V 平台级中断控制器的寄存器访问、线路配置和中断完成协议。驱动只识别硬件来源号和上下文编号。平台负责映射寄存器、解析设备树、选择逻辑 CPU 和提供中断安全锁。


> ax-riscv-plic 派生自 https://github.com/arceos-org/riscv_plic

## 快速开始

### 添加依赖

默认配置提供无堆的 `Plic`，写寄存器和认领中断需要独占借用。需要并发控制的工作区调用方启用 `alloc` 功能，锁和上下文表只在探测时分配。

```toml
[dependencies]
ax-riscv-plic = { workspace = true, features = ["alloc"] }
```

### 检查与测试

在 TGOSKits 根目录执行以下命令。驱动测试用分开的 32 位读写控制线程交错，平台测试检查目标翻译和失败时的缓存。两个 QEMU 套件分别验证双控制器下的块设备投递和串口中断。

```bash
cargo xtask clippy --package ax-riscv-plic --package somehal --package axplat-dyn
cargo xtask cross-test --arch x86_64 --package ax-riscv-plic --lib
cargo xtask cross-test --arch x86_64 --package somehal --lib
cargo xtask arceos test qemu --arch riscv64 --test-group rust --test-case virtio-plic-routing
cargo xtask starry test qemu --arch riscv64 -c qemu/riscv64-serial-irq
```

## 集成方式

原来的 `Plic::irq_handler()` 能复制出多个 `PlicIrqHandler`，调用方可以直接写入共享的使能字。即使平台在外面加锁，其他持有者仍可绕过它。现在每片控制器只有一个运行期端口。旧调用方需要把配置、认领和完成一起迁移，回退时也要一并还原驱动和平台适配。

### 端口所有权

平台为每片 PLIC 独占一份对齐的 MMIO 映射，通过 `Plic::new` 建立寄存器句柄。调用 `Plic::into_port` 前需结束底层操作及未完成的认领。该方法消耗句柄，检查来源上限、上下文和映射长度，清零来源优先级，仅重置交给平台使用的上下文。端口发布后，`init_context` 只打开指定上下文的阈值，不能再次清空整行使能位。

`PlicPort` 接收实现 `IrqSaveLock` 的独立锁。平台必须保证映射的有效期覆盖端口和所有认领凭据。`somehal` 用 `MappedPlic` 将映射和端口一起持有，逐核入口与设备共用同一实例。中断路径不分配内存，不查找设备注册表。

### 并发配置

`configure_source` 在写入前校验目标，`disable_source` 屏蔽该实例上所有已绑定上下文中的对应位。同一来源的配置、迁移和完成共用 `SourceGate`。每次只持有一个来源锁，读改写使能位时才嵌套取得对应的字锁。两级锁都先保存并关闭本地中断，释放时恢复原状态。锁内不等待处理函数，也不调用上层处理逻辑。

[PLIC 使能位布局](https://docs.riscv.org/reference/plic/plic-enables.html)决定来源 31 位于第一个字，32 和 33 共享第二个字。只锁来源会让两个写入者覆盖彼此的位。驱动按字索引在不同上下文间复用锁，减少预分配数量，代价是相同字索引的短暂互斥。其他字和其他控制器可以独立更新。

### 原上下文完成

`claim` 返回的 `PlicClaim` 绑定原端口、上下文和来源。超出固件声明但仍在寄存器布局内的来源由驱动在原上下文直接完成，随后报告 `UnexpectedSource`。超出布局的值不会写回。两种情况都不会进入分发。

根据 [PLIC 完成规则](https://docs.riscv.org/reference/plic/plic-completion.html)，原上下文已经屏蔽来源时，硬件可能忽略完成写入。因此 `try_complete` 在原使能位仍有效时直接完成一次。遇到禁用或迁移时，驱动保存优先级、置零、临时打开原使能位、完成、清除临时位，再恢复优先级。`registers::fence` 使用 RISC-V 的 `fence iorw, iorw`，在寄存器操作与锁交接之间同时约束设备访问和普通内存访问。

临时位未能打开时，驱动恢复优先级，返回原凭据供持有者重试。丢弃未完成的凭据会尝试完成一次。成功后凭据被消耗，析构时不会再次写完成寄存器。

### 文档

在驱动目录执行以下命令可以查看本地接口文档。

```bash
cargo doc --no-deps --open
```

在线文档：[docs.rs/ax-riscv-plic](https://docs.rs/ax-riscv-plic)

# 贡献

1. Fork 仓库并创建分支
2. 在本地运行格式化与检查
3. 运行与该 crate 相关的测试
4. 提交 PR 并确保 CI 通过

# 许可证

本项目采用 Apache License 2.0 许可证。详情见 [LICENSE](./LICENSE)。
