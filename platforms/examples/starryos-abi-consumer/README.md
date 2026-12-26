# StarryOS 用户执行接口的独立消费示例

这是独立的 Cargo 工作区，唯一直接依赖是 `starryos`。平台契约可从 `starryos::platform` 取得。使用设备树的外部平台可启用 `starryos/fdt`，并通过 `BootIf` 提供设备树。`run_user_image` 从已准备的用户任务调用运行时，将体系结构提供的寄存器映像绑定到当前调度上下文，再经统一检查进入用户态。`deliver_signal` 将信号帧的构造和恢复交给外部提供者。

默认配置使用 `starryos/linux`，由 `start` 为 StarryOS 注册外部系统调用处理器。`ExampleContext` 在两种配置下都使用数组实现寄存器和内存访问接口，让同一个处理器接收外部提供的上下文。

从 TGOSKits 根目录执行编译检查。

```bash
cargo check --manifest-path platforms/examples/starryos-abi-consumer/Cargo.toml --target x86_64-unknown-none
rustup target add armv7a-none-eabi
cargo check --manifest-path platforms/examples/starryos-abi-consumer/Cargo.toml --target armv7a-none-eabi --no-default-features
```

以下命令在 ARMv7-A 的 QEMU 用户模式运行同一个处理器，验证有效地址读取、越界访问被拒绝、未知调用交回调用方。通过时输出 `STARRY_ARMV7_ABI_PASSED`。

```bash
cargo rustc --manifest-path platforms/examples/starryos-abi-consumer/Cargo.toml \
  --release --target armv7a-none-eabi --no-default-features --features armv7-probe \
  --example armv7_abi -- -Clink-arg=-e_start
qemu-arm -cpu cortex-a9 platforms/examples/starryos-abi-consumer/target/armv7a-none-eabi/release/examples/armv7_abi
```

该运行检查覆盖系统调用扩展。完整内核启动还需实际平台提供启动、地址转换和异常返回实现，并补齐所选应用二进制接口的系统调用和信号帧。
