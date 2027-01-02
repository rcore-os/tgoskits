---
sidebar_position: 5
sidebar_label: "宿主测试"
---

# 宿主测试：在包里声明，在工作区执行

`cargo xtask test` 在开发机上执行快速的 Rust 正确性测试。它不等于 `cargo test --workspace`：内核、固件和设备驱动往往依赖特定架构，不能用宿主机的默认功能验证。需要真实启动、IRQ 或板卡证据时，请选[系统套件](./test_infra.md)。

```bash
cargo xtask test --since origin/dev  # 已提交差异影响的宿主包
cargo xtask test                     # 所有已准入的宿主包和组合
cargo xtask test check               # 校验声明和系统测试输入，不启动目标
```

## 如何加入

在包自己的 `Cargo.toml` 中声明组合，这也是唯一的准入开关。普通包只需第一段。要测试多个 feature 组合就依次追加，不必再改 CI 或另一个包名表。

```toml
[[package.metadata.axbuild.std_test_profiles]]
name = "default"

[[package.metadata.axbuild.std_test_profiles]]
name = "host-test-only"
no_default_features = true
features = ["host-test"]
```

- `name` 用于识别组合，不会启用同名 feature。省略 `features` 不额外启用功能；只有 `no_default_features = true` 才关闭默认功能。
- 没有声明就不运行。只声明第二段就只跑第二段；需要保留默认功能的测试应显式列出。Starry 有 `default`、`rknpu+jpeg+rga`、`kvm` 三组，所以一个包可能有多次调用。
- `xtask` 先从 Cargo 元数据检查整个目录，拒绝旧字段 `std_test_features`、不存在的功能、重复名称及重复组合，再做增量选择。包按名称稳定排序，同包按声明顺序展开。配置未提交时不能靠 `--since` 验证。
- 编译成功不是测试通过。核对选中的包、每个组合的实际用例数、退出状态及汇总；没有受影响的包与选中后没有执行测试是不同结果。

## 测试放在哪里

遵循 [test-quality](https://github.com/rcore-os/tgoskits/blob/dev/.agents/skills/test-quality/SKILL.md)。内部算法、解析、状态机和错误转换在模块内验证；`<crate>/tests/` 通过公开 API 验证行为，不用路径包含生产源码。不要用假的调度器或设备证明真实系统语义。

可用 `python3 .agents/skills/update-std-tests/scripts/std_test_candidates.py audit --repo-root . --format markdown` 盘点未声明的包。清单是候选，不是通过证据。迁移时原先只写过组合但未实际准入的 `ax-api`、`ax-input`、`ax-sync`、`scope-local` 维持原范围；以后单独评估，不移除它们的真实测试或 feature。

## 快速测试与手动验证

默认 std 测试用小规模输入验证功能和错误处理。并发用例等到对方确实进入目标状态才继续。超时逻辑可以用可控时钟推进，真实时间上限仅用于防止测试卡住。文件系统测试用内存块设备、分区表和目录数据验证读写、重挂载和失败恢复。

性能测量放在软件包的 `benches/`，从仓库根目录手动运行。

```bash
cargo bench -p ax-io --features alloc --bench host_io
cargo bench -p ax-sched --bench remove
```

需要验证真实镜像兼容性时，在 Linux 主机上手动运行以下命令。准备好 Python 3、`e2fsprogs` 1.47 或更高版本、`dosfstools`、`blkid` 和 `truncate`，并为临时镜像留出空间。

```bash
cargo xtask test-fs-images
```

该命令单独启用 `host-image-tests`，覆盖 rsext4 的两种缓存配置、分区与根文件系统扩容、FAT 和 axbuild 镜像操作。各组分别执行，失败或未运行任何用例都会报错。镜像验证和基准测试均不进入主 CI。

`someboot` 的启动产物检查需要跨架构编译、反汇编和链接。CI 在启动检查中单独执行一次，各个 std 配置只验证宿主机上的功能。在装有仓库工具链、交叉编译目标和二进制分析工具的 x86_64 Linux 主机上，可用 `cargo xtask test-boot-artifacts` 复验。
