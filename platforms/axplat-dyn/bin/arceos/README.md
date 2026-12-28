# ArceOS 动态平台入口

此处只装配 ArceOS 内核和 Hello World，生成 `arceos` 可执行文件。[`src/main.rs`](src/main.rs) 用 `#[platform::export]` 明确选择九项板级实现，用 `#[axplat_dyn::primary_cpu]` 和 `#[axplat_dyn::secondary_cpu]` 绑定主次核回调，并在 `main()` 中直接调用 `arceos_helloworld::run()`。其他内置 Rust 应用使用独立的[共享入口](../../../../apps/arceos/runner/)。编译输入由 `ax_config::CommonConfig` 和 `ArceosConfig` 表达，内置配方位于仓库根目录下的 `tools/axbuild/src/arceos/config/presets/`。

动态平台启用 `smp` 时，两个入口属性必须放在同一个 Rust 模块内。未启用时，次核属性会丢弃整个函数，包括签名和函数体。

## 1. 构建输入

`prepare_arceos_request()` 将来源、用户覆盖、本次环境及 CLI 解析为完整请求，Cargo 和运行入口消费同一结果。

### 1.1 内置配方

`config ls` 列出名称、板卡和 target；`config show` 展示实际配置但不写快照。可以直接构建，不必先导出文件。

```bash
cargo xtask arceos config ls
cargo xtask arceos config show --preset qemu-aarch64
cargo xtask arceos build --preset qemu-aarch64
```

只有裸 `arceos qemu` 在没有应用来源时默认选取 Hello 配方；显式 `--package` 不自动套用该板卡策略。

### 1.2 用户文件

`--config local.toml` 可提供完整自定义输入；同时传 `--preset`，或在文件中声明 `preset`，则应用稀疏覆盖。显式文件缺失、未知键、类型错误和选择器冲突均报错，不生成默认文件。

```bash
cargo xtask arceos build --preset qemu-aarch64 --config local.toml
```

数组整体替换，功能开关增删与 `unset` 的使用方法见[配置说明](../../../../docs/docs/build/configuration.md)。用户显式设置的 `app-c` 相对文件目录解析，内置路径相对工作区根解析。

## 2. 运行资源

QEMU、U-Boot 与远程板卡 TOML 描述启动和部署，不参与编译字段合并；DTB、ITS 与 VM 等资源保留各自格式及位置。

### 2.1 QEMU 配置

[`boards`](../../boards) 按板卡或模拟平台保存运行配置。例如，可用 `--qemu-config` 选择 `platforms/axplat-dyn/boards/qemu-aarch64/arceos/qemu-aarch64.toml`。应用目录自己的 `qemu-<arch>.toml` 可以描述专用磁盘、宿主服务、超时和成功规则。

### 2.2 显式导出

`defconfig <preset>` 使用 `export_config()` 原子写出展开 TOML 到 `tmp/axbuild/config/<package>/build-<target>.toml`，不保留控制键，也不把有效 CPU 默认容量改写为显式上限。写出成功后才更新文件选择并清空旧 SMP 和运行配置；失败保留原文件与快照。
