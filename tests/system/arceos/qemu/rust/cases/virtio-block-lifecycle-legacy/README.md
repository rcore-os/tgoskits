# VirtIO block 的 legacy transport 验证

## 1. 与 modern 用例的关系

本目录只提供一次独立启动所需的 QEMU 设备配置，测试实现与
[`virtio_block_lifecycle`](../../../../common/rust/src/virtio_block_lifecycle/mod.rs) 共用同一份代码：真实的
写、刷新与读回比对，Flush 请求头中 sector 为零的真实描述符回读，真实 IRQ 完成通知，以及
正常、延迟、拒绝三种复位路径和停止队列后的 DMA 所有权回收，都由同一实现执行，没有为
legacy 复制或放宽任何判定。

两次启动必须在各自的声明里出现，因为它们的运行条件不同：
`virtio-block-lifecycle` 声明现代设备（`virtio-mmio.force-legacy=false`）并携带隐藏
`FEATURES_OK` 的拒绝夹具；本启动声明 legacy 设备（`virtio-mmio.force-legacy=true`），
设备集里没有该夹具。

## 2. 布局自证

`fault.rs` 在真实探测入口为每个块夹具读取设备自报的
`Transport::requires_legacy_layout()` 并记录，同一启动内的夹具必须一致，否则立即失败。
`run_legacy()` 断言记录值与 legacy 相符，`run_modern()` 断言为 modern，因此两次启动都不用
配置推断“自己应该是哪种 transport”。

## 3. 协商拒绝的位置

Legacy MMIO 没有 `FEATURES_OK` 握手（见
[modern 用例说明](../virtio-block-lifecycle/README.md) 1.4 节），因此本启动不提供隐藏该位的
设备，其配置里也没有 `rejected-disk`。`run_legacy()` 显式断言该夹具确实不存在；如果把它加回
本启动，夹具自身的“注册必须失败”断言会直接失败，不会变成静默跳过。确认位的负例只由
modern 启动覆盖，那里保留原有判定。

## 4. 运行

```bash
cargo xtask arceos test qemu --arch aarch64 --test-group rust --test-case virtio-block-lifecycle-legacy
cargo xtask arceos test qemu --arch riscv64 --test-group rust --test-case virtio-block-lifecycle-legacy
```

输出必须包含 `ARCEOS_TEST_END feature=virtio-block-lifecycle-legacy` 与
`ArceOS test suite run OK!`，失败匹配沿用 panic 传播。

本启动登记 AArch64 与 RISC-V 的 QEMU `virt`。两个机型都提供 legacy virtio-mmio 设备；
RISC-V 侧设备嵌套在顶层 `soc`（`simple-bus`）里、中断由 `interrupt-parent`（PLIC）声明、
requester 上没有 `dma-coherent`，可达范围与一致性同样由平台直连 DMA provider 证明。
其他架构、PCI transport 与实板不由此用例证明。
