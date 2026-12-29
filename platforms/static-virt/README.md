# 静态 QEMU virt 平台

这个示例是独立的 Cargo 工作区，只依赖 ArceOS 内核库。平台应用持有引导入口、链接脚本、处理器区域、内存清单、GICv2、PL011 和本地定时器，并在本地 `Machine` 上显式导出九项平台实现。平台准备引导处理器后，将 `PrimaryBoot` 交给 `arceos::Kernel::<Machine>::new(boot).run(kernel_main)`。应用创建工作任务并等待其退出。工作任务以单次定时器睡眠至少 25 毫秒，醒来后核对单调时钟。主任务回收后输出 `static virt: timer wake and task switch completed`，随后由运行时关机。

- AArch64 通过 `arceos/builtin-arch` 选择官方处理器后端。此配置不启用性能监测单元，设备树解析和动态平台组件不进入依赖图。
- ARMv7-A 由本项目的 `armv7.rs` 提供本地中断、屏障、处理器局部寄存器、陷阱向量和任务切换实现。它使用真实的特权指令，并通过同一平台契约接入运行时。
- 两个目标均使用 QEMU `virt` 的 GICv2、128 MiB 内存和一个处理器，使用恒等地址运行。两者均提供串口、物理计数器和单次中断定时器。ARMv7-A 另可选择 `armv7-paging`，由本项目提供短描述符页表、TTBR0 安装和 TLB 失效。用户态、处理器间中断、内核线程局部存储和浮点上下文未纳入示例配置。

在示例目录执行以下编译检查。ARMv7-A 需要固定工具链的 `rust-src` 组件。

```sh
cargo check --target aarch64-unknown-none-softfloat
cargo check --target armv7a-none-eabi -Z build-std=core,alloc
cargo check --target armv7a-none-eabi -Z build-std=core,alloc --features armv7-paging
```

将目录复制到仓库之外时，把 [Cargo.toml](Cargo.toml) 两处 ArceOS 路径依赖改为实际内核路径，并选择仓库 [rust-toolchain.toml](../../rust-toolchain.toml) 声明的工具链。平台 ELF 的入口为 `_start`，链接地址为 `0x40200000`。AArch64 入口要求 EL1，ARMv7-A 入口要求 SVC，且引导交接须关闭地址转换和数据缓存。编译检查覆盖类型与条件编译。

## 链接与启动验收

在示例目录使用固定工具链执行以下命令。仓库任务工具只装配工作区中的平台。

```sh
cargo build --release --target aarch64-unknown-none-softfloat
timeout 20s qemu-system-aarch64 -machine virt,gic-version=2,secure=off,virtualization=off \
  -cpu cortex-a57 -smp 1 -m 128M -nographic \
  -kernel target/aarch64-unknown-none-softfloat/release/static-virt

cargo build --release --target armv7a-none-eabi -Z build-std=core,alloc
timeout 20s qemu-system-arm -machine virt,gic-version=2,secure=off,virtualization=off \
  -cpu cortex-a15 -smp 1 -m 128M -nographic \
  -kernel target/armv7a-none-eabi/release/static-virt

cargo build --release --target armv7a-none-eabi -Z build-std=core,alloc --features armv7-paging
timeout 20s qemu-system-arm -machine virt,gic-version=2,secure=off,virtualization=off \
  -cpu cortex-a15 -smp 1 -m 128M -nographic \
  -kernel target/armv7a-none-eabi/release/static-virt
```

以上三种配置均已用 QEMU 10.2.2 验证。验收时检查串口完成消息和 QEMU 退出状态 0。启用 ARMv7-A 分页时，启动日志还应显示虚拟内存管理初始化。
