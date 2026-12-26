# Axvisor 外部后端示例

示例作为独立 Cargo 工作区使用 `axvisor` 内核库。它以内存状态实现 `GuestBackend`，覆盖客户机目录、启动筛选、创建、生命周期操作和状态查询的接口类型。验收范围为编译检查。

下游平台实现 `axvisor::platform` 的平台契约，然后把主核启动参数交给 `axvisor::start`。初始化完成后，应用创建自己的虚拟化后端并调用 `axvisor::backend::boot_guests`，由 Axvisor 选择启动盘和客户机，再由后端启动客户机。使用 Rust 标准库入口的平台可以打开 `std-compat`，将 `axvisor::start_std` 绑定到主核并在 `main` 中调用 `boot_guests`。多核平台打开 `smp`，将 `axvisor::start_secondary` 绑定到次核。上述入口只需 `axvisor` 和平台提供的接口，选择内置虚拟化后端时才打开 `axvm`。

在 TGOSKits 工作区根目录使用固定工具链检查 `s390x` 的 `runtime` 和 `smp` 入口。仓库外平台负责提供该目标的硬件接口和标准库支持。

```bash
CARGO_TARGET_DIR=target/check-axvisor-external cargo check \
  --manifest-path platforms/examples/axvisor-backend/Cargo.toml \
  -Z build-std=std,panic_abort --target s390x-unknown-linux-musl
```
