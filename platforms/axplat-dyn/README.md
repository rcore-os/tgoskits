# 动态平台

## 1. 选择可执行程序

从下表选择系统。每个入口都是独立的 Cargo 包，负责选择内核、应用和硬件能力。平台库的[源码入口](src/lib.rs)定义启动绑定，板卡启动阶段由[启动模块](src/boot/)负责。

| 系统 | 最终程序入口 | 内核库 | 构建示例 |
| --- | --- | --- | --- |
| ArceOS | [bin/arceos](bin/arceos/src/main.rs) | [arceos](../../kernels/arceos/src/lib.rs) | `cargo xtask arceos build --arch aarch64` |
| Starry | [bin/starry](bin/starry/src/main.rs) | [starry](../../kernels/starry/src/lib.rs) | `cargo xtask starry build --arch aarch64` |
| Axvisor | [bin/axvisor](bin/axvisor/src/main.rs) | [axvisor](../../kernels/axvisor/src/lib.rs) | `cargo xtask axvisor build --arch aarch64` |

ArceOS 的 Rust 应用由入口作为库链接。使用 C 应用时，[C 适配器](adapters/arceos-c/)提供静态库。Starry 的用户空间从[根文件系统](bin/starry/rootfs/)准备，Axvisor 的客户机配置跟随板卡维护。

## 2. 适配新板卡

先在 [boards](boards/) 找相近板卡。以 [Rock 4D](boards/rock-4d/) 为例，`hardware/` 保存系统各自需要的设备树，`boot/` 保存固件引导配置，`starry/` 和 `axvisor/` 保存各自的运行参数。测试断言在 [tests/system](../../tests/system/) 中。构建默认值由 [axbuild](../../tools/axbuild/src/) 提供。

仅需使用 Starry 时，下面的命令会导出平台工程及其依赖。目标目录必须尚未创建。

```sh
cargo xtask platform export --kernel starry --output ../my-starry-board
```

需要自行接管启动或实现新指令集时，参考[平台契约](../../docs/docs/architecture/platform/contract.md)和[静态平台示例](../static-virt/)。直接依赖 `starry` 可通过 `starry::platform` 获取硬件接口，通过 `starry::user_abi` 获取用户态接口。
