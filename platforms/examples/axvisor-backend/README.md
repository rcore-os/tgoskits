# Axvisor 外部后端示例

示例作为独立 Cargo 工作区使用 `axvisor` 内核库，关闭默认功能。它以内存状态实现 `GuestBackend`，覆盖客户机目录、启动筛选、创建、生命周期操作和状态查询的接口类型。验收范围为编译检查。

在 TGOSKits 工作区根目录使用固定工具链检查 `s390x` 目标。该指令集没有 AxVM 内置后端。

```bash
CARGO_TARGET_DIR=target/check-axvisor-external cargo check \
  --manifest-path platforms/examples/axvisor-backend/Cargo.toml \
  -Z build-std=std,panic_abort --target s390x-unknown-linux-musl
```
