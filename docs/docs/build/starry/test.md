---
sidebar_position: 4
sidebar_label: "测试"
---

# Starry 测试

常规整套使用 `cargo xtask test qemu --os starry --arch riscv64`，加 `--plan` 先看启动批次；板测改用 `cargo xtask test board --os starry --board <板型>`。接入和迁移见[测试基础设施](../test_infra)。以下 OS 专用命令用于兼容原有筛选及专项参数。

Starry 测试直接从 `tests/system/starry/` 根目录发现用例，通过 **build wrapper**（含 `build-{target}.toml` 的目录）确定构建配置。相同 Cargo 编译身份的 case 共享一次内核构建，避免重复编译；独立的 VM、rootfs 和板卡资源仍按 case 加载。

测试编排（用例发现、分组构建、资产准备、结果判定）由 `tools/axbuild/src/test/` 提供统一框架，核心原则是 **OS 只构建一次，逐 case 运行**——用例先按 wrapper 发现，再按完整 Cargo 编译配置合并。共享框架的完整说明见 [测试基础设施](../test_infra)；本文描述 Starry 特有的测试目录结构和用例组织方式。

## 1. 命令

Starry 测试分为 QEMU 和板卡两类，QEMU 路径需要在架构、目标或列表模式中选择一种。

```text
cargo xtask starry test qemu --arch <arch> [--test-case <case>] [--list]
cargo xtask starry test board --board <type> --server <host> --port <port> [--test-case <case>] [--list]
```

`--arch` 与 `--target`/`--list` 三选一（`test qemu`）。

`-c/--test-case` 可以选择 `qemu/system/ltp-syscalls/<id>`，例如
`cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/execve03`。
`<id>` 必须出现在 `tests/system/starry/qemu/standard/system/ltp/ltp-syscalls/cases.txt` 或对应架构的
`cases-<arch>.txt`；选择后只安装并运行这个 LTP wrapper，保留其完成数量和文件系统检查。
使用 `-c qemu/system/ltp-syscalls` 仍执行整个 LTP 集合及 native 隔离回归；
`--list` 仍列出 QEMU 用例与分组，具体 LTP ID 从这些清单读取。

## 2. 目录结构

Starry 的测试目录按运行环境和功能分类，构建配置仍由最近的 build wrapper 提供；公开 case ID 不要求与物理目录相同。

```text
tests/system/starry/
├── qemu/
│   ├── standard/
│   │   ├── build-*.toml
│   │   ├── system/<功能分类>/<项目>/
│   │   └── openrc/
│   └── x86_64/{ahci-single,e1000,timer-preemption}/
├── board/<板型>/<场景>/
└── common/{runner,cmake,include,network}/
```

与 [ArceOS 测试](../arceos/test)（区分 `rust/` 和 `c/` 子目录）不同，Starry 从 `tests/system/starry/` 根目录直接发现 QEMU/board 用例，不按语言分子目录。

### 2.1 Build Wrapper 的意义

`qemu/standard/build-*.toml` 提供通用内核构建配置；system 根 CMake 递归收集分类下的项目，按稳定项目ID构建和安装。`qemu/system` 等公开选择器由 `tools/axbuild/src/test/normal/starry/layout.rs` 映射到物理目录。AHCI、E1000及timer专用场景保留各自运行配置；是否复用编译取决于实际 Cargo 身份，不由分类目录名决定。

运行 profile 继续决定启动边界：ARM 的 perf/icount、根扩容和只读挂载使用显式配置；OpenRC 与 TTY 共用启动，ARM 同组额外检查 GICv2，普通 system 仍使用 GICv3。功能分类不增加启动，也不意味着所有场景都合成一次启动。

## 3. QEMU 测试执行流程

Starry 的 QEMU 测试执行链位于 `starry/test/qemu_run.rs::test_qemu()`。核心是 **build group 分组 → 每组一次内核编译 → 逐 case 注入 rootfs 资产并运行 QEMU**。下图描述从 CLI 到结果判定的完整数据流。

```mermaid
flowchart TD
    A["test_qemu(CLI args)"] --> B["parse_test_target<br/>解析 arch/target"]
    B --> C["discover_qemu_cases<br/>递归发现 qemu-{arch}.toml"]
    C --> D["prepare_request + qemu_test_request<br/>清空 smp，准备默认 board"]
    D --> E["prepare_case_build_groups<br/>按 build config 路径分组"]
    E --> F["逐 build group"]
    F --> G["build_artifact<br/>编译内核 ELF + AXBT map"]
    G --> H["prepare_qemu_cases<br/>加载 QEMU config + 解析 rootfs 路径"]
    H --> I["ensure_qemu_case_rootfs_paths<br/>确保所有 rootfs 已下载"]
    I --> J["逐 case：run_qemu_case"]
    J --> K["apply_grouped_qemu_config<br/>注入 runner 脚本和 marker"]
    K --> L["prepare_case_assets<br/>准备 rootfs 副本/overlay（含缓存）"]
    L --> M["patch_rootfs(Discard) + apply_smp"]
    M --> N["run_qemu_with_prepared_case_assets<br/>启动 QEMU"]
    N --> O{"success_regex?"}
    O -->|是| P["ok: case_name"]
    O -->|否| Q["bail: 中止整个测试"]
```

### 3.1 关键步骤源码行为

下表把执行图中的关键节点映射到对应源码入口。

| 步骤 | 源码位置 | 行为 |
|------|----------|------|
| 用例发现 | `qemu_discovery.rs::discover_qemu_cases()` | 递归扫描 `tests/system/starry/`，通过 `nearest_build_wrapper()` 关联每个用例到最近的 `build-*.toml` |
| 默认预设 | `config::presets::default_qemu_preset()` | 在 `tools/axbuild/src/starry/config/presets/mod.rs` 中按 target 显式映射到静态 QEMU 编译预设；不支持的 target 返回错误 |
| 构建分组 | `qemu_test::prepare_case_build_groups()` | 先按 `build_config_path` 发现，再按 Cargo 编译身份合并；每组共享 `(request, cargo)` |
| 内核编译 | `build_artifact()` | 调用共享 Cargo 装配 + `postprocess_starry_artifact()`，生成 AXBT map 并按需处理 uImage |
| QEMU config | `read_qemu_config_from_path_for_cargo()` | 从用例的 `qemu-<arch>.toml` 加载，替换 managed rootfs 路径 |
| rootfs 准备 | `ensure_qemu_case_rootfs_paths()` | 区分 default rootfs（`ensure_rootfs_in_tmp_dir`）和 managed rootfs（`ensure_optional_managed_rootfs`） |
| grouped 校验 | `validate_grouped_qemu_commands()` / `normalize_qemu_test_commands()` | 禁止同时声明 `shell_check_steps` 与 `test_commands`，并拒绝空命令 |

### 3.2 单个 case 运行

每个 case 在 QEMU 运行前完成以下处理：

1. **Grouped runner 注入**：登录 profile 脚本自动执行 runner，同时创建一个无命令的被动步骤匹配 `STARRY_GROUPED_TESTS_PASSED`，并把 grouped 失败标记追加到顶层 `fail_regex`。
2. **SMP 覆盖**：`apply_smp_qemu_arg()` 从 QEMU config 反读 `-smp` 值（`smp_from_qemu_arg`），写入用例声明的核数。
3. **Timeout 缩放**：`apply_timeout_scale()` 按 `AXBUILD_TEST_TIMEOUT_SCALE` 放大。
4. **资产准备**：`prepare_case_assets()` 进入共享的 `test/case/` 层（见 [测试基础设施](../test_infra#7-资产准备与-rootfs-缓存)），Starry 的 staging 钩子注入 DNS，guest 包环境钩子按 `STARRY_APK_REGION` 重写 APK 源。
5. **rootfs 补丁**：`patch_rootfs()` 把 prepared rootfs 路径写入 QEMU `-drive`，模式为 `EnsureDiskBootNet`，写策略为 `RootfsWritePolicy::Discard`。
6. **Host HTTP**：`start_qemu_case_host_http_server()` 按需启动。
7. **目标侧 Backtrace**：Starry 构建默认保留帧指针和 DWARF 信息，构建器把 AXBT map 和 Starry 的 AXKS 符号表放入 initramfs；测试直接匹配目标串口中的函数名和 `file:line`，不再通过 `BACKTRACE`/`DWARF` 环境变量切换能力。`ostool` 不支持把 host initramfs 交给非 UEFI 的 x86_64 直接启动路径，因此需要 map 的 x86_64 用例必须声明 `uefi = true`；其它 direct loader 由其架构启动协议接收 initramfs。未切换到 UEFI 的 direct x86_64 用例会保留地址级回溯并跳过 host initramfs 注入。

### 3.3 失败语义

Starry QEMU 测试采用**首例失败即中止**策略：任一 case 失败时 `bail!("starry qemu test aborted: case ... failed")`，不继续运行后续 case。这与 ArceOS/Axvisor 的"收集全部失败后汇总"策略不同。

## 4. Board 测试

板级用例通过 `board-{board_name}.toml` 配置文件定义，发现算法递归扫描目录匹配 `board-*.toml`，每个 board case 通过 `nearest_build_wrapper()` 向上查找最近的 build wrapper 确定构建配置。`--test-case` 和 `--board` 支持按用例名和板卡名过滤；`--test-case` 可以接收逗号分隔的多个用例。

板卡执行分为两个阶段：先按规范化后的 `build-{target}.toml` 路径分组，每个构建配置只编译一次并保存 ELF；随后逐个加载各自的 board TOML、环境要求和 session 资产，用保存的 ELF 启动板卡。这样 CI 规划器可以把同一构建配置的增量用例合并为一行，例如 `--test-case exec-cache,native-hardware-smoke --board orangepi-5-plus`，同时保留不同 feature、SMP 或日志设置的构建配置边界。

OrangePi 5 Plus 的 `robot-flow` 与 `uvc-v4l2` wrapper 使用完全相同的 Cargo 编译身份，并启用两类 case 所需的 feature 超集（包括 `starry/uvc`），因此 `--board orangepi-5-plus --test-case robot-flow,uvc-v4l2` 只编译一次内核；两个 case 仍从各自的 `board-*.toml` 加载启动命令、判定规则和 session 文件。两个 wrapper 都保留自己的 `build-{target}.toml`，让最近 wrapper 发现规则保持明确；构建分组阶段按规范化后的完整 Cargo identity 合并它们，而不是按路径误拆成两个构建组。

## 5. GroupedCaseRunnerConfig

Starry 的 grouped runner 标记前缀由 `GroupedCaseRunnerConfig` 定义（`starry/test/assets.rs`），生成的日志形如：

```text
STARRY_GROUPED_TEST_BEGIN: step=1/3 epoch=... command=/usr/bin/test-a
STARRY_GROUPED_TEST_PASSED: step=1/3 epoch=... status=0 command=/usr/bin/test-a
STARRY_GROUPED_TESTS_PASSED
```

axbuild 通过这些结构化标记精确统计每条命令的通过/失败状态。生成的被动步骤使用 `STARRY_GROUPED_TESTS_PASSED` 作为 `success_regex`（全部通过），QEMU 顶层 `fail_regex` 匹配单步 `STARRY_GROUPED_TEST_FAILED:`；runner 只有在没有单步失败时才会打印全部通过标记。runner 脚本生成和 marker 协议的完整说明见 [测试基础设施](../test_infra#8-grouped-runner-协议)。
