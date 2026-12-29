# ArceOS 应用共享入口

内置 Rust 应用保留各自的软件包和功能开关。`arceos-app-runner` 复用 `axplat_dyn::default_platform!` 提供的九项板级实现，通过 `Kernel` 显式交接主次核，并在 `main()` 调用本次选中的应用库。Hello World 单独使用[平台示例](../../../platforms/axplat-dyn/bin/arceos/)，不会与此入口同时链接。

继续使用应用的软件包名，不需要直接选择 runner：

```bash
cargo xtask arceos build --arch aarch64 -p arceos-thread-test
cargo xtask arceos qemu --arch aarch64 -p arceos-thread-test
cargo xtask platform export --kernel arceos --package arceos-thread-test --output /tmp/arceos-threads
```

构建工具按应用名查找 `app-<软件包名>` 并一次启用一个选择器，发布按应用命名的镜像。独立导出保留选中的应用及其本地依赖。应用注册和 Rust 入口分别见 [`Cargo.toml`](Cargo.toml) 与 [`src/application.rs`](src/application.rs)。
