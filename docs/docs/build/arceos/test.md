---
sidebar_position: 4
sidebar_label: "测试"
---

# ArceOS 测试

常规整套使用 `cargo xtask test qemu --os arceos --arch riscv64`，加 `--plan` 先看启动批次；板测改用 `cargo xtask test board --os arceos --board <板型>`。接入和迁移见[测试基础设施](../test_infra)。以下 OS 专用命令用于兼容原有筛选及专项参数。

ArceOS 系统测试按执行环境组织。模拟器从 `tests/system/arceos/qemu/` 选择场景，实机从 `board/<板型>/` 选择场景。两者复用 `common/` 下的测试实现与构建支持。Cargo `[[test]]` 形式的 crate 测试使用 [`cargo xtask ktest qemu`](../ktest)，不混入系统测试组。

`tools/axbuild/src/test/normal/arceos/` 负责解释测试清单，`tools/axbuild/src/execution/` 提供共用的构建和运行能力。具有相同有效构建身份的用例共享编译；同一批次只启动一次，批次内逐项执行并判定结果。共用流程见[测试基础设施](../test_infra)。

## 命令

通过 `cargo xtask arceos test qemu` 触发 ArceOS 测试，支持按架构、测试组和用例名过滤：

```text
cargo xtask arceos test qemu --arch <arch> [--test-group <group>] [--test-case <case>]
```

ArceOS 测试命令支持通过 `--test-group` 选择测试组（`rust`、`c` 或自定义组），通过 `--test-case` 过滤特定用例。不指定 `--test-group` 时默认运行 Rust、C 和自定义组。Rust组中`--test-case`选择测试ID（如`task-yield`）或批次ID（如`general`）；省略时按suite.toml顶部run_order运行当前架构支持的全部批次。原Rust all批次已改名general。旧的 `--test-group axtest` 只返回迁移提示，不再做目录发现。

## 测试组

`--test-group` 使用组名，不加 `qemu/` 前缀。下面的路径相对于 `tests/system/arceos/`，板卡名由 `cargo xtask arceos test board --list` 单独列出。

| 组 | 场景入口 | 说明 |
|----|----------|------|
| `rust` | `qemu/rust/suite.toml` | 按架构与批次选择 Rust 测试 |
| `c` | `qemu/c/suite.toml` | 选择 C/POSIX 测试 |
| `cpu` | `qemu/cpu/normal/suite.toml` | 选择架构、特权级与镜像类型 |
| `drivers` | `qemu/drivers/suite.toml` | 按设备组合启动 |
| `boot` | `qemu/boot/` | 按启动场景选择配置 |
| 自定义 | `qemu/<group>/` | 通过 `--test-group` 选择 |

例如，`cargo xtask arceos test qemu --arch aarch64 --test-group cpu --list` 会列出 CPU 批次及其成员。板卡使用独立的启动配置：`board/orangepi-5-plus/suite.toml` 将 `pmu`、`ipi`、`cpufreq` 合并在 `kernel` 批次中，`user-entry` 由 `pmu-user` 批次执行。

### 组分发逻辑

`discovery.rs::selected_qemu_test_groups()` 根据 `--test-group` 决定要执行的 `QemuTestFlow` 集合。不指定 `--test-group` 时默认执行 `rust`、`c` 和所有自定义组。每个 flow 映射到独立的处理函数：

| QemuTestFlow | 处理函数 | 说明 |
|--------------|----------|------|
| `Rust` | `rust_suite::test_rust_qemu()` | feature-based runner，共享编译 |
| `C` | `c_suite::test_c_qemu()` | 按所选批次生成 C 调用表 |
| `Generic(group)` | `directory::test_generic_qemu()` | 自定义组，走共享发现流程 |

分发后，每个 flow 独立打印进度（`[N/M] arceos <flow> qemu <case>`）和结果汇总（`QemuTestSummary`），最终由 `summary.finish_with_total_detail()` 统一判定退出码。

## Rust 用例

`common/rust/` 只维护一个 `arceos-test-suit` 包。模拟器与板卡可以选择不同的测试成员，而无需复制实现。修改 QEMU 顺序时编辑 `qemu/rust/suite.toml` 的 `run_order`，修改实现时进入 `common/rust/src/`。

```text
tests/system/arceos/
├── common/rust/
│   ├── Cargo.toml
│   ├── build.rs        # 按当前环境的清单生成目标函数表
│   └── src/
└── qemu/rust/
    ├── suite.toml
    ├── cases/
    ├── build-{target}.toml
    └── qemu-{arch}.toml
```

### 执行流程

Rust执行链位于 `test/normal/arceos/runner.rs::test_qemu()` → `rust_suite::test_rust_qemu()` → `discovery.rs::discover_rust_qemu_cases()` → `qemu.rs::prepare_qemu_cases()` → `runner.rs::run_prepared_qemu_groups()`。下图和步骤描述从 CLI 到 QEMU 运行的完整数据流。

```mermaid
flowchart TD
    A["test_qemu(CLI args)"] --> B["parse_test_target<br/>解析 arch/target"]
    B --> C["selected_qemu_test_groups<br/>选择要执行的 flow"]
    C --> D["discover_rust_qemu_cases<br/>读取嵌套批次并展开features"]
    D --> E["prepare_qemu_cases<br/>逐批次装配Cargo + QEMU"]
    E --> F["group_arceos_qemu_cases_by_build_identity<br/>按构建配置和实际features分组"]
    F --> G["逐 build group：<br/>app.build() 编译一次内核"]
    G --> H["逐批次：run_qemu_case"]
    H --> I["run_qemu_with_axtest_coverage<br/>启动 QEMU"]
    I --> J{"success_regex 匹配?"}
    J -->|是| K["ok: case_name"]
    J -->|否| L["failed: case_name"]
    K --> M["QemuTestSummary"]
    L --> M
```

关键步骤的源码行为：

| 步骤 | 源码位置 | 行为 |
|------|----------|------|
| 用例枚举 | `discovery.rs::discover_rust_qemu_cases()` | 读取schema3的run_order和具名batches/tests；按批次和成员arches过滤，默认按run_order运行全部有效批次；显式未知或不支持的选择报错 |
| 请求装配 | `qemu.rs::prepare_qemu_cases()` | 对每个 feature 调用 `arceos.prepare_request()`（`SnapshotPersistence::Discard`，测试不写回快照），加载 `build-<target>.toml` 与 `qemu-<arch>.toml` |
| Feature 注入 | `qemu.rs::add_cargo_feature()` | 把 feature 名追加到 `cargo.features` 并排序去重 |
| SMP | `qemu.rs` | `request.smp` → Build Config `max_cpu_num` → 默认 `1`，调用 `apply_smp_qemu_arg()` 写入 `-smp` |
| 构建分组 | `runner.rs::group_arceos_qemu_cases_by_build_identity()` | 按构建配置、软件包和实际features分组；相同有效构建身份共享内核编译 |
| 内核编译 | `runner.rs::run_prepared_qemu_groups()` → `app.build()` | 每个 build group 调用一次 `ostool_build::cargo_build()`，产物为 ELF |

### Feature 专属覆盖

`apply_rust_qemu_feature_overrides()` 为部分 feature 覆盖 QEMU 最后一个 shell-check 步骤的 `success_regex`，并覆盖根 `fail_regex` 和 `timeout`，因为它们的判定语义与普通测试正常返回并输出套件成功标记的语义不同：

| Feature | 覆盖行为 |
|---------|----------|
| `debug-panic-path` | 成功要求预期panic正文、`BACKTRACE_BEGIN ... kind=panic`及符号/行号；失败 `ARCEOS_TEST_FAIL`；timeout ≤30s |
| `lockdep-detect` | 先出现 `LOCKDEP_TRYLOCK_OK`，再出现 `lockdep: lock order inversion detected`；失败 "did not report"；timeout ≤30s |
| `task-stack-guard-page` | 成功匹配 guard page hit；失败 "was not hit"；timeout ≤30s |
| `task-wait-queue-remote-wake` (riscv64) | 追加 `-accel tcg,thread=single`，强制单线程 TCG 以保证唤醒顺序确定性 |

### 单个 case 运行

`qemu.rs::run_qemu_case()` 在 QEMU 运行前准备测试资产。Rust 测试用 `BACKTRACE = "y"` 保留帧指针，用 `CARGO_PROFILE_RELEASE_DEBUG = "line-tables-only"` 保留源码位置。构建器从最终 ELF 生成 AXBT map。带 host-initramfs 的用例把 map 放入 `/symbols/kernel.axbt`，目标输出直接包含函数名和 `file:line`。map 尚未就绪时保留地址级回溯，测试只应断言目标实际输出的协议和符号字段。

1. **Host HTTP fixture**：若用例 QEMU TOML 声明了 `[host_http_server]`，启动 `HostHttpServerGuard`（见 [测试基础设施](../test_infra#10-host-http-fixture)）。
2. **覆盖率**：`run_qemu_with_axtest_coverage()` 在启用 `AXTEST_COVERAGE` 时额外配置 QEMU monitor 和覆盖率正则。
3. **目标侧断言**：`debug-backtrace`要求目标回溯有有效帧和符号；`debug-panic-path`另要求预期panic正文及符号/行号；测试不依赖宿主 ELF、DWARF 或 `addr2line`。

### FAT32 rootfs 准备

`rootfs::prepare_default_qemu_fat32_rootfs()` 为需要磁盘的 feature（如 `fs-basic`、`general`）在 `tmp/axbuild/runtime-assets/arceos/rust/` 下生成临时 FAT32 镜像，并补丁到 QEMU 的 `-drive`。这与 Starry/Axvisor 的 managed rootfs 注入是不同的路径——ArceOS 不经过共享的 `test/case/` 资产注入层。

## C 用例

`qemu/c/suite.toml` 的 `run_order` 指定批次顺序，`batches.general.tests` 登记测试 ID 和 C 函数入口，实现放在 `qemu/c/src/`。默认的 `general` 批次只启动一次，`all` 是它的兼容别名。用 `--test-case` 可以只选择其中一个成员：

```bash
cargo xtask arceos test qemu --arch aarch64 --test-group c --test-case mem
```

`c_suite.rs::test_c_qemu()` 按选择结果准备构建和运行配置。生成的声明头用于校验函数原型，调用表只包含选中成员；即使多个成员共用编译特性，也不会多执行其他成员。任一成员失败即中止批次，全部通过才输出与这次选择对应的 `C_BATCH_OK` 标记。

## C 应用构建管线

除了测试场景外，ArceOS 还支持独立的 C 应用构建（`arceos/cbuild.rs`），用于将 C 源码编译为在 ArceOS 上运行的可执行文件。此管线通过 `ax-libc` 包提供 C 语言支持：

```mermaid
flowchart TD
    A["build_c_app()"] --> B["构建 ax-libc 静态库<br/>(cargo build -p ax-libc)"]
    B --> C["编译 axlibc C 源码<br/>→ libc.a"]
    C --> D["编译用户 C 源码<br/>→ app .o 文件"]
    D --> E["归档 libc.a"]
    E --> F["链接 ELF<br/>rust_lib + libc + app + linker.x"]
    F --> G["strip 生成最终二进制"]
```

构建步骤：
1. **构建 ax-libc**：先编译 `ax-libc` Rust 包，生成 `libax_libc.a` 静态库和 `linker.x` 链接脚本
2. **编译 C 运行时**：将 `components/compat/ax-libc/c/` 下的 C 源码（如 `libc.c`）交叉编译为 `.o` 文件并归档为 `libc.a`
3. **编译用户 C 源码**：将用户 C 源码目录下的文件交叉编译为 `.o` 文件
4. **链接**：将 Rust 静态库、C 运行时库、用户程序和链接脚本合并为 ELF 可执行文件
5. **Strip**：去除调试信息生成最终二进制

C 交叉编译使用与目标架构匹配的 musl 工具链（如 `aarch64-linux-musl-gcc`），编译标志包含 `-ffreestanding -nostdlib -static` 等裸机选项，以及来自 ax-libc 的头文件路径。

### C 测试流程与 C 应用构建管线的关系

`cargo xtask arceos test qemu --test-group c` 由测试层读取 `qemu/c/suite.toml`，生成所选成员的调用表，再把源码和生成的头文件交给 C 应用构建管线。构建管线只负责生成可执行文件，不解释测试组和批次。启动 QEMU 并核对输出仍由测试层负责。
