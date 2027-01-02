---
sidebar_position: 10
sidebar_label: "测试基础设施"
---

# 测试基础设施

## 选入口

| 目的 | 入口 | 谁决定成员 |
| --- | --- | --- |
| 验证开发机上能证明的行为 | `cargo xtask test` | 包内的 [Cargo 元数据](./test) |
| 验证某个系统目标 | `cargo xtask test qemu`、`test board` | `tests/system`、套件声明与 Cargo 测试目标 |
| 启动应用 | `cargo xtask app qemu`、`app board` | `apps/<os>/` 下的运行配置 |
| 校验检查归属与机器条件 | `cargo xtask ci check` | 产品目录与 CI 声明双向核对 |
| 复现 CI 检查 | `cargo xtask ci test --group starry` | CI 规划器；默认不运行实体板卡 |

应用和系统可以共用构建器，但默认范围不同。系统目标不指定 `--case` 就是整套；应用可能交互、写盘或长跑，启动必须点名，或者显式选择 QEMU 常规批次。普通命令不读 `.github`；只有 `ci` 才需要 CI 规划器和 runner 配置。

```bash
cargo xtask app check
cargo xtask app qemu --os arceos --arch riscv64 --app helloworld
cargo xtask app qemu --os starry --arch x86_64 --app git --plan --json
cargo xtask app qemu --os axvisor --arch aarch64 --list
```

- ArceOS 以应用包及就近构建配置为准，普通 `helloworld` 与 EFI、initramfs 等场景分开。仅有 Cargo 包的辅助工具不是可运行应用。
- [Starry 应用](./starry/app) 可用 `app.toml` 声明手工范围、能力和输入。宿主准备、目标环境准备和板端初始化不能互换。
- AxVisor 以应用组和客体启动关系为准，组内共享输入必须一致。外部应用根只在显式选择时使用；压力和手工场景不因添加配置而进入常规批次。

## 按目标运行系统测试

省略 `--case` 就是该目标在主 CI 的整套，包括配套的内核测试、跨架构测试和声明的变体。先看计划再决定是否占用设备：

```bash
cargo xtask test check
cargo xtask test qemu --os starry --arch riscv64 --list
cargo xtask test qemu --os arceos --arch aarch64 --plan --json
cargo xtask test qemu --os starry --arch riscv64
cargo xtask test board --os starry --board aka-00-sg2002
```

`test check` 校验产品输入和宿主组合；`app check` 检查应用目录。`--list` 给出可选项和限制，`--plan` 展开批次、变体和配置来源。查询支持 `--json`，请检查版本字段，不再从产品记录读取 CI 归属。查询不构建客户机、不下载镜像、不占板、不写入运行快照。记录数不等于启动数：同一批次可有多个成员。可选输入缺失会给出原因，不输出密钥。

普通开发环境可以用 `cargo xtask test qemu --os arceos --arch x86_64 --portable`。这是 **main 中不要求专用环境的子集**，不是“忽略本机缺失的依赖”。它不能和专用资源、非 main 或范围外的显式 ID 混用。普通工具缺失仍会报错，子集通过不代表整套通过。

`--case` 可重复或用逗号分隔，按 ID、目录前缀或 `ID@变体` 过滤；拼错其中一项也会失败。`--tier` 默认为 `main`，`nightly` 和 `manual` 需要显式选择。无自动判定的手工配置只能列出，不能当作通过。应用、性能、NixOS 和专项入口不属于普通整套。

Starry 的 `[axbuild] standalone = true` 不进入自动层级。例如 `cargo xtask test qemu --os starry --arch x86_64 --tier manual --case qemu/x86_64/kvm-vmx` 需要支持嵌套虚拟化的 Intel 主机，和普通 `kvm` 内核测试不同。

一台机器不能同时具备 Intel VMX 和 AMD SVM。`cargo xtask test qemu --os axvisor --arch x86_64 --plan` 可查看两组；实际执行时分别在对应机器传 `--resource vmx`、`--resource svm`。单组通过不能代表整套通过。真板必须指定板型，不能由架构推测。

### 新用例如何加入 CI

1. 在 `tests/system/<os>/qemu` 或 `tests/system/<os>/board` 下选择已有套件。独立场景沿用 `qemu-<arch>.toml` 或 `board-<board>.toml`、最近的匹配 `build-*.toml`，以及该场景必需的准备文件、资产与成功/失败判定。例如热启动的 `prepare.toml` 负责生成目标 ELF，不能只复制运行配置。
2. 如果已有 `suite.toml`、CPU/驱动批次、Starry 分组或 AxVisor 共享启动组，在原声明中增加成员，保持启动顺序和清理约定。不会按文件名猜测测试函数或再独立启动组成员。包内配套测试由 Cargo 测试目标、`axtest` 元数据及运行配置发现。
3. 普通用例继承目录策略，**不改 CI**。只有需要隔离时才加 `suite-policy.toml`。从环境根到配置目录逐层应用 `[defaults]`，再应用本层 `[target.<架构或板型>]`。层级和资源可覆盖，能力与依赖累加；`inputs` 相对策略文件目录。例：

```toml
[target.x86_64]
resource = "cpu"
requires = ["vmx"]
```

4. 执行 `cargo xtask test check`，再看对应目标的 `--plan`，核对实际批次，最后实跑。用 `cargo xtask ci check` 核对自动变体的唯一归属和机器能力。只有新增目标、资源或分层才改 `.github/ci/checks`。`--since <ref>` 只在能确定单项影响时缩小范围；共享输入、删除、未知路径和无法比较的基线按目标扩大。无影响与错误的选择器不同。

用例依赖 `apps/` 中的客体或共享输入时，把相对路径写到消费方 `suite-policy.toml` 的 `inputs` 中，例如 `tests/system/arceos/qemu/boot/warm-handoff/`。CI 根据这些声明定位目标，删除或共享输入不能依赖手写应用名表。复跑、可选环境和共享启动许可只在原有作用域生效，不推给任意后代。

Starry 板测共享 DTB 使用 `${workspace}/platforms/…` 等显式锚点。一般相对路径相对原始配置，命令行覆盖相对调用目录，临时 TOML 不改变基准。会话文件仍以用例目录为准。缺省 DTB 不等于显式指定 DTB。

### 迁移对照

| 原入口或声明 | 新入口或声明 |
|---|---|
| `cargo xtask starry test qemu --arch riscv64` | `cargo xtask test qemu --os starry --arch riscv64`（含配套测试） |
| `cargo xtask arceos test qemu --arch riscv64 -g rust -c task-yield` | `cargo xtask test qemu --os arceos --arch riscv64 --case rust/task-yield` |
| `cargo xtask starry test board --board aka-00-sg2002` | `cargo xtask test board --os starry --board aka-00-sg2002` |
| 系统检查的 `command`、`cases`、`group` | `[[check.suite]]` 声明目标和资源，成员由套件持有 |
| `cargo xtask starry app qemu -t git --arch riscv64` | `cargo xtask app qemu --os starry --app git --arch riscv64` |
| `requirements.toml`、`suite-variants.toml` | 原目录的 `suite-policy.toml` |
| 外部包名表、`std_test_features` 或 Rust 固定组合 | 包内 `[[package.metadata.axbuild.std_test_profiles]]` |

旧的 OS 专用测试命令保留一个发布周期，用于原有筛选和专项参数；普通入口迁移后不要在 CI 写回点名串。`cargo xtask test` 和 `cargo xtask test --since origin/dev` 仍是[宿主测试](./test)，诊断用 `ktest`、`cross-test` 不变。

## 共享执行设施

`tools/axbuild/src/execution/` 提供测试与应用共用的执行能力，普通测试组织位于 `test/normal/`，Cargo/axtest机制位于 `test/ktest/`。共用执行分为两层：

- **发现与分组层**（`execution/qemu/`）：用例发现、build wrapper 分组、QEMU 启动控制、结果聚合和 `--list` 渲染。ArceOS、Starry、Axvisor 三者共享。
- **资产注入层**（`execution/case/`）：rootfs 副本、overlay 注入、rootfs 缓存、grouped runner 协议和六种 pipeline 类型。Starry 和 Axvisor 共享；ArceOS 使用自己的 feature-based runner（见 [ArceOS 测试](./arceos/test)），不经过 rootfs 注入。

本文从源码角度描述这套共享框架的核心契约，作为 [Std 白名单测试](./test)、[内核测试](./ktest) 和各系统测试文档（[ArceOS](./arceos/test)、[Starry](./starry/test)、[Axvisor](./axvisor/test)）的底层参考。

## 1. 设计原则

框架围绕一个核心原则展开：**OS 只构建一次，逐 case 运行**。具有相同 Build Config 的用例归入同一个 build group，组内共享一次内核/hypervisor 编译，随后每个 case 独立准备资产、启动 QEMU、匹配结果。这避免了 N 个用例触发 N 次内核编译。

```mermaid
flowchart LR
    A["tests/system/&lt;os&gt;/"] --> B["discover_qemu_cases<br/>递归扫描"]
    B --> C["nearest_build_wrapper<br/>向上查找 build-*.toml"]
    C --> D["group_cases_by_build_config<br/>按 build config 分组"]
    D --> E["prepare_case_build_groups<br/>每组一次内核构建"]
    E --> F["逐 case 准备资产"]
    F --> G["resolve_case_pipeline<br/>Plain/Grouped/C/Sh/Python/Rust"]
    G --> H["启动 QEMU + 匹配结果"]
```

## 2. 模块布局

源码按"发现 → 分组 → 资产 → 运行"分层，避免把目录扫描、构建编排和 QEMU 调用耦合在同一处。

| 代码位置 | 作用 |
|----------|------|
| `tools/axbuild/src/execution/mod.rs` | 共用执行模块根，声明 `board`/`build`/`case`/`qemu`/`suite`/`timing`/`host_http` |
| `tools/axbuild/src/execution/suite.rs` | suite/group 根目录解析：`suite_root()`、`group_dir()`、`discover_group_names()` |
| `tools/axbuild/src/execution/qemu/discovery.rs` | QEMU 用例发现：`discover_qemu_cases()`、`nearest_build_wrapper()`、build wrapper 解析 |
| `tools/axbuild/src/execution/qemu/grouping.rs` | build group 分组：`group_cases_by_build_config()`、`prepare_case_build_groups()` |
| `tools/axbuild/src/execution/qemu/config.rs` | 用例 TOML 字段加载：`test_commands`、`host_http_server`、subcase 发现 |
| `tools/axbuild/src/execution/qemu/boot.rs` | QEMU 启动控制：`apply_smp_qemu_arg()`、`smp_from_qemu_arg()`、`apply_timeout_scale()`、`qemu_timeout_summary()` |
| `tools/axbuild/src/rootfs/qemu/` | QEMU rootfs drive 补丁与 `RootfsWritePolicy` 写入策略 |
| `tools/axbuild/src/execution/qemu/tree.rs` | `--list` 输出的用例树渲染 |
| `tools/axbuild/src/execution/qemu/summary.rs` | `QemuTestSummary` 结果聚合 |
| `tools/axbuild/src/execution/case/types.rs` | 核心数据模型：`TestQemuCase`、`CasePipeline`、`CaseAssetLayout`、`GroupedCaseRunnerConfig` |
| `tools/axbuild/src/execution/case/assets.rs` | 资产准备入口：`prepare_case_assets()`、`resolve_case_pipeline()`、rootfs 缓存 |
| `tools/axbuild/src/execution/case/hash.rs` | rootfs 缓存键计算：`case_asset_cache_key()` |
| `tools/axbuild/src/execution/case/layout.rs` | 每个 case 的工作目录布局：`case_asset_layout()` |
| `tools/axbuild/src/execution/case/grouped_runner.rs` | grouped runner 脚本生成与 marker 协议 |
| `tools/axbuild/src/execution/case/cache.rs` | rootfs 缓存镜像读写与有效性判断 |
| `tools/axbuild/src/execution/case/shell.rs` | Shell pipeline 资产准备 |
| `tools/axbuild/src/execution/build/` | C/Python/Rust pipeline 的交叉编译编排（CMake、toolchain、wrappers） |
| `tools/axbuild/src/execution/host_http.rs` | `HostHttpServerGuard`：测试期 host 侧 HTTP fixture |
| `tools/axbuild/src/execution/timing.rs` | `AXBUILD_TIMING:` 阶段计时 |
| `tools/axbuild/src/execution/board.rs` | 板级测试的共享发现与运行 |
| `tools/axbuild/src/test/std.rs` | host 端 std 白名单测试（独立流程，见 [Std 白名单测试](./test)） |

## 3. Suite 与 group 发现

`suite.rs` 定义测试资产的根路径约定：

```rust
pub(crate) fn suite_root(workspace_root: &Path, os_name: &str) -> PathBuf {
    workspace_root.join("tests/system").join(os_name)
}
```

`suite_root()` 负责定位系统目录，组名由各系统在相应的运行环境下解析。`qemu/` 放模拟器场景，`board/<板型>/` 放实机场景。只有跨环境复用的代码或资源才放在系统级 `common/`，不作为第三类测试入口。只供同一环境使用的资源就近存放。

| 系统 | 场景与执行入口 |
|------|----------------|
| ArceOS | `qemu/rust/`、`qemu/c/`、`qemu/cpu/`、`qemu/drivers/`、`qemu/boot/` 以末级目录名选择；`board/orangepi-5-plus/suite.toml` 复用 `common/` 下的 Rust 和 CPU 入口。 |
| Starry | `qemu/standard/` 保存通用场景，`qemu/x86_64/` 等保存专用场景。实机测试在 `board/`，`nixos/` 使用独立手动入口。 |
| Axvisor | `qemu/profiles/` 只放配置模板，龙芯板测在 `board/loongson-3a6000-ll/`。默认板测还查找 `tests/benchmarks/axvisor/`，应用分组与仓库测试分开解析。 |

目录归类不改变选择器。例如，`cargo xtask arceos test qemu --arch aarch64 --test-group rust --list` 列出 Rust 组，`cargo xtask arceos test board --list` 列出实机批次。前者不会把 `board/` 或 `common/` 当成模拟器组。

## 4. 用例发现与 build wrapper

### 4.1 QEMU 用例定位

`discovery.rs` 递归扫描 group 目录，按文件特征识别用例和构建边界。核心概念是 **build wrapper**——一个含有 `build-<target>.toml`（或旧式 `build-<arch>.toml`）的目录，定义一组共享相同构建配置的用例。

```mermaid
flowchart TD
    A["walk_qemu_case_dirs(group_dir)"] --> B{"当前目录含<br/>qemu-&lt;arch&gt;.toml?"}
    B -->|是| C["记录为用例"]
    B -->|否| D["继续递归子目录"]
    C --> E["nearest_build_wrapper<br/>向上查找 build-*.toml"]
    D --> E
    E --> F{"找到唯一<br/>build config?"}
    F -->|是| G["归入该 build group"]
    F -->|否 / 多个| H["报错"]
```

`nearest_build_wrapper(test_group_dir, case_dir, ...)` 从用例目录开始**逐级向上**查找，直到遇到恰好一个 `build-*.toml` 的目录：

```rust
loop {
    let build_configs = build_config_paths(dir)?;
    match build_configs.as_slice() {
        [build_config_path] => return Ok(TestBuildWrapper { ... }),
        [] => {}  // 继续向上
        _ => bail!("...multiple build-*.toml configs..."),
    }
    if dir == test_group_dir { bail!("...not under a build wrapper..."); }
    dir = dir.parent()?;
}
```

这个设计让用例可以任意嵌套：只要向上能找到一个 build wrapper，用例就继承它的构建配置。一个 wrapper 下含多个 `build-*.toml` 时直接报错（目标推断场景下不允许歧义）。

用例由 `qemu-<arch>.toml` 标记。`qemu_config_name(arch)` 生成 `qemu-{arch}.toml`；一个用例目录可以同时含多个架构的 QEMU 配置（如 `qemu-aarch64.toml` 和 `qemu-riscv64.toml`），`--arch` 选择其中之一。

### 4.2 旧式 build config 兼容

`legacy_build_config_candidates(dir, target)` 支持旧式 `build-<arch>.toml` 命名（如 `build-aarch64.toml`），从 target 名提取 arch 前缀后查找。当前推荐使用 `build-<target>.toml`（完整 target triple）。

## 5. Build group 分组

`grouping.rs` 先按 `build_config_path` 收集用例，再按最终 `Cargo` 配置合并编译身份相同的组：

```rust
pub(crate) fn group_cases_by_build_config<T: BuildConfigRef>(
    cases: &[T],
) -> Vec<QemuCaseGroup<'_, T>> {
    // 按 build_config_path 聚合，保留首次出现顺序
}
```

`prepare_case_build_groups()` 为每个路径组调用 `prepare_context(build_config_path)`，得到 `(ResolvedRequest, Cargo)`，再用 `Cargo` 的完整编译字段合并等价组。随后组内每个用例复用这一次内核构建产物，只各自准备运行资产和启动 QEMU；运行阶段仍恢复用例自己的 build config 路径，读取独立的 VM 配置和 initramfs。这样 runtime 配置差异不会被错误地当作编译差异，同时避免重复 Cargo 编译。

## 6. Pipeline 类型与解析

> 本节描述的资产注入层（`execution/case/`）由 **Starry 和 Axvisor** 共享。ArceOS 的 Rust/C 用例使用 feature-based runner（每次启动选一个 feature 运行），不经过 rootfs 注入和 pipeline 解析，详见 [ArceOS 测试](./arceos/test)。

每个 QEMU 用例在资产准备阶段由 `resolve_case_pipeline(case)` 判定其 pipeline 类型。判定基于用例目录下的特征文件，**同一目录同时命中多个 pipeline 会直接报错**：

```rust
pub(crate) fn resolve_case_pipeline(case: &TestQemuCase) -> anyhow::Result<CasePipeline> {
    let mut pipelines = Vec::new();
    if case.is_grouped() { pipelines.push(CasePipeline::Grouped); }       // test_commands 非空
    if case_c_source_dir(case).is_dir() { pipelines.push(CasePipeline::C); }        // c/
    if case_sh_source_dir(case).is_dir() { pipelines.push(CasePipeline::Sh); }      // sh/
    if case_python_source_dir(case).is_dir() { pipelines.push(CasePipeline::Python); }  // python/
    if case_rust_source_dir(case).is_dir() { pipelines.push(CasePipeline::Rust); }      // rust/
    if pipelines.len() > 1 { bail!("...defines multiple asset pipelines..."); }
    Ok(pipelines.into_iter().next().unwrap_or(CasePipeline::Plain))
}
```

六种 pipeline 的触发条件与行为：

| Pipeline | 触发条件 | 资产准备行为 |
|----------|----------|-------------|
| `Plain` | 以上均不满足 | 不创建 per-case rootfs 副本，直接把共享 rootfs 交给系统 rootfs patcher；测试路径通过 `RootfsWritePolicy::Discard` 隔离 guest 写入 |
| `Grouped` | QEMU TOML 中 `test_commands` 非空 | 生成 runner 脚本注入 `/usr/bin/`，逐条执行 shell 命令并打印 marker |
| `C` | 含 `c/` 子目录 | CMake 交叉编译 C 程序，产物注入 overlay 的 `/usr/bin/` |
| `Sh` | 含 `sh/` 子目录 | shell 脚本注入 overlay |
| `Python` | 含 `python/` 子目录 | 交叉编译 Python wheel/site-packages，写入 musl loader 搜索路径 |
| `Rust` | 含 `rust/` 子目录（须含 `Cargo.toml`） | `cargo build --release` 交叉编译为 musl 静态二进制，注入 `/usr/bin/` |

需要注入的 pipeline（Grouped/C/Sh/Python/Rust）会创建 per-case rootfs 副本；Plain 用例不创建副本。`CasePipeline::as_str()` 用于日志和缓存键。

### 6.1 Rust pipeline

Rust pipeline（`test/build/rust.rs`）交叉编译用例 `rust/` 目录下的 Cargo 项目：

1. `rust_musl_target(arch)` 把架构名映射到 musl target triple（如 `aarch64` → `aarch64-unknown-linux-musl`）；
2. `rustup target add <triple>` 确保目标已安装；
3. 解压 rootfs 获取目标 sysroot，由 `write_cross_bin_wrappers()` 生成交叉工具包装器；
4. 可选执行 `prebuild.sh`（在目标 Alpine 环境中运行，用于 `apk add` 原生依赖）；
5. 设置 `CARGO_TARGET_<TRIPLE>_LINKER` 指向 `cross-bin/ld`，执行 `cargo build --release`；
6. 产物复制到 overlay 的 `/usr/bin/`。

二进制名取自 `Cargo.toml` 的 `[[bin]]` name，缺失时回退到 package 名。

### 6.2 Rootfs 解包完整性校验

rootfs 解包（`debugfs rdump`）的权限决策：Linux 上按有效 uid、完整 uid/gid 映射与 `CAP_CHOWN` 决定是否进入 fakeroot，需要 fakeroot 但不可用时在启动 debugfs 前失败。非 Linux Unix 宿主（如 macOS）没有可用的 fakeroot（常见打包是 shell shim，会拆坏 `-R` 引号参数并假成功退出 0），因此直接执行 debugfs，并在解包后用 `debugfs -R "ls -p /"` 校验镜像顶层条目在暂存目录中全部存在，不得只信任退出码。`ls -p` 行格式为 `/inode/mode/uid/gid/name/`，文件条目末尾多一段 `/<size>/`，名字固定取第 5 段。

### 6.3 宿主交叉工具

`test/build/toolchain.rs` 的 `write_cross_bin_wrappers()` 统一为 C、分组 C 和 Rust 流水线生成普通名称及 `<gnu_tool_prefix>-<tool>` 包装器。架构信息继续来自 `CrossCompileSpec`，工具查找复用 `support::process`。

| 宿主条件 | 工具执行方式 |
| --- | --- |
| 找到目标架构的 qemu-user | 保持现有路径，通过 qemu-user 执行 staging root 内的 binutils |
| 没有 qemu-user | 查找宿主原生 `<gnu_tool_prefix>-<tool>`，包装器直接执行该工具；缺少工具立即失败 |

两条路径均保留 staging root 作为目标 sysroot。宿主 binutils 版本必须能够处理该 sysroot 的 ELF 特性；例如旧工具不识别 `.relr.dyn` 时，链接错误会向外传播，需要升级交叉工具链。`rootfs::runtime::sync_runtime_dependencies()` 按 `readelf`、`llvm-readelf`、`<gnu_tool_prefix>-readelf` 的顺序选择宿主 ELF 检查工具，继续使用已有的递归依赖同步逻辑。

原生 binutils 只能替代构建工具。`prebuild.sh` 找到 qemu-user 时沿用原路径；否则由
目标 `qemu-system-*` 启动 `/guest/linux/linux-qemu`，通过 9P 挂载工作目录并执行同一脚本。
失败、提前退出或超时都会使资产准备失败。

## 7. 资产准备与 rootfs 缓存

### 7.1 工作目录布局

`case_asset_layout(workspace_root, target, case_name)` 为每个需要注入的用例生成工作目录，位于 `target/<target>/qemu-cases/<case_name>/` 下：

```text
target/<target>/qemu-cases/<case_name>/
├── runs/<pid>-<seq>/                 # 每次运行独立目录（CASE_RUNS_DIR_NAME）
│   ├── staging-root/                 # 解压的 rootfs（提取 Alpine sysroot）
│   ├── build/                        # CMake 构建缓存
│   ├── overlay/                      # 注入 rootfs 的覆盖层
│   ├── guest-bin/                    # guest 命令包装脚本
│   ├── cross-bin/                    # 交叉工具链 wrapper
│   ├── cmake-toolchain.cmake         # CMake 工具链文件
│   └── case-rootfs.img               # per-case rootfs 副本
└── cache/                            # 跨运行复用
    ├── apk-cache/                    # APK 下载缓存
    └── rootfs/                       # 预注入 rootfs 缓存镜像（{sha256}.img）
```

`next_case_run_id()` 用 `<pid>-<sequence>` 生成运行目录名，`CASE_RUN_ID` 是进程级原子计数器。构建缓存（`build/`、`apk-cache/`）跨运行保留以加速重复测试；rootfs 副本在运行后删除。

### 7.2 缓存键

`case_asset_cache_key()`（`hash.rs`）计算一个 SHA-256 键，决定预注入 rootfs 缓存是否有效。缓存命中时跳过整个注入流程（C/Python pipeline 中最昂贵的步骤）：

```rust
pub(super) fn case_asset_cache_key(arch, target, pipeline, case, shared_rootfs, config) -> String {
    let mut hasher = Sha256::new();
    hash_token(&mut hasher, "v3");                          // 缓存格式版本
    hash_token(&mut hasher, arch);
    hash_token(&mut hasher, target);
    hash_token(&mut hasher, case.display_name);
    hash_token(&mut hasher, pipeline.as_str());
    for var in &config.cache_env_vars {                     // 如 STARRY_APK_REGION
        hash_token(&mut hasher, var);
        hash_token(&mut hasher, std::env::var(var).unwrap_or_default());
    }
    if pipeline == C { hash_file(CMAKE_TOOLCHAIN_TEMPLATE); }    // 仅 C pipeline
    if pipeline == Python { hash_token(PYTHON_PIPELINE_CACHE_VERSION); }
    if pipeline == Rust { hash_token(RUST_PIPELINE_CACHE_VERSION); }
    if pipeline == Grouped { hash_grouped_runner_config(...); }
    hash_rootfs_fingerprint(shared_rootfs);                 // rootfs 内容指纹
    hash_tree(case.case_dir);                               // 用例目录全部文件
    hash_file(case.qemu_config_path);                       // QEMU 配置
    format!("{:x}", hasher.finalize())
}
```

缓存键纳入的要素解释了为什么某些变更会令缓存失效：

| 变更 | 是否失效 | 原因 |
|------|---------|------|
| 修改用例目录下任何文件 | 是 | `hash_tree(case.case_dir)` |
| 修改 QEMU TOML | 是 | `hash_file(qemu_config_path)` |
| 更换/更新 rootfs 镜像 | 是 | `hash_rootfs_fingerprint` |
| 切换 `STARRY_APK_REGION` | 是 | `cache_env_vars` 含该变量 |
| 修改 CMake 工具链模板 | 仅 C pipeline | 条件性 hash |
| 修改 grouped runner 配置 | 仅 Grouped | 条件性 hash |

缓存的 rootfs 镜像存放在 `cache/rootfs/{sha256}.img`。`is_valid_rootfs_cache_image()` 要求文件存在且大小不小于 1 MiB；命中时通过 `copy_file_fast`（优先 reflink）复制到 per-case 路径，跳过 overlay 构建和 `inject_overlay`。

### 7.3 Rootfs 写入隔离

`prepare_case_assets_sync()` 返回 `PreparedCaseAssets`，其中包含 `rootfs_path`、可清理的 per-case rootfs 副本、运行目录和 pipeline 信息，不再返回额外 QEMU 参数。QEMU 参数补丁由各系统运行层在拿到 prepared rootfs 后完成。

Starry 测试通过 `patch_rootfs()` 写入 rootfs drive，Axvisor 测试通过 `patch_qemu_rootfs_path()` 写入 rootfs drive，两者都使用 `RootfsWritePolicy::Discard`。该策略会移除全局 `-snapshot`，并仅给匹配的 rootfs drive 设置 `snapshot=on`；这样 Plain 用例可共享基础 rootfs，带注入的 pipeline 可使用 per-case 副本，同时 guest 写入不会落回源镜像。

运行结束后 `remove_case_rootfs_copy()` 删除 per-case 副本（仅大镜像，保留构建缓存），并清理本次运行目录；失败只打印 warning，不掩盖测试本身的失败。

## 8. Grouped runner 协议

Grouped pipeline（`test_commands` 非空）通过一个生成的 shell 脚本在 guest 内顺序执行多条命令，并用结构化 marker 报告每条命令的状态。`GroupedCaseRunnerConfig` 由各子系统提供，定义 marker 前缀：

```rust
pub(crate) struct GroupedCaseRunnerConfig {
    pub(crate) runner_name: String,             // 脚本文件名
    pub(crate) runner_path: String,             // guest 内路径，如 /usr/bin/axbuild-runner
    pub(crate) autorun_profile_script: Option<String>,  // 可选：登录后自动执行
    pub(crate) begin_marker: String,            // 如 STARRY_GROUPED_TEST_BEGIN
    pub(crate) passed_marker: String,
    pub(crate) failed_marker: String,
    pub(crate) all_passed_marker: String,
    pub(crate) all_failed_marker: String,
    pub(crate) success_regex: String,           // QEMU 成功判定
    pub(crate) fail_regex: String,
}
```

Starry 的前缀是 `STARRY`，生成的日志形如：

```text
STARRY_GROUPED_TEST_BEGIN: step=1/3 epoch=... command=/usr/bin/test-a
STARRY_GROUPED_TEST_PASSED: step=1/3 epoch=... status=0 command=/usr/bin/test-a
...
STARRY_GROUPED_TESTS_PASSED
```

### 8.1 脚本生成

`write_grouped_case_runner_script()` 把 `test_commands` 编译为一个 shell 脚本，写入 overlay 的 `/usr/bin/`。每条命令的执行模板：

```sh
step=$((step + 1))
now=$(date +%s 2>/dev/null || printf unknown)
printf '%s: step=%s/%s epoch=%s command=%s\n' <BEGIN> "$step" "$total" "$now" <label>
if sh -c <quoted_command>; then
    printf '%s: step=%s/%s epoch=%s status=0 command=%s\n' <PASSED> ...
else
    status=$?
    printf '%s: step=%s/%s epoch=%s status=%s command=%s\n' <FAILED> ... "$status" ...
    failed=1
fi
```

命令标签（`grouped_command_label`）：单行且 ≤120 字符的命令原样使用，否则取 SHA-256 摘要前缀，避免日志过长。全部命令执行后根据 `failed` 标志输出 `all_passed_marker` 或 `all_failed_marker`。

### 8.2 自动执行

`GroupedCaseExecution::GuestInit` 表示由客户机启动流程执行 grouped runner。Starry 的磁盘根通过 `platforms/axplat-dyn/bin/starry/rootfs/etc/init.d/starry-autorun` OpenRC 服务调用 `/usr/bin/starry-run-case-tests`；该服务显式加载 `/etc/profile.d/starry.sh`。`apply_grouped_qemu_config()` 生成不含 `shell_prefix`/`shell_cmd` 的被动步骤，匹配整组成功标记，并把 grouped 失败正则追加到 QEMU 顶层。`External` 表示共享框架不生成或启动 grouped runner；Axvisor 使用该配置，并在用例发现阶段拒绝非空 `test_commands`，其命令执行由显式 `shell_check_steps` 负责。

## 9. QEMU 启动控制

`boot.rs` 只负责显式的测试运行控制，**不**管理 QEMU machine/CPU/firmware（那些由 QEMU TOML 提供）：

| 函数 | 作用 |
|------|------|
| `apply_smp_qemu_arg(qemu, smp)` | 把 CLI `--smp` 写入 `-smp <n>`，覆盖 TOML 中的值 |
| `smp_from_qemu_arg(qemu)` | 从 QEMU args 反读 `-smp` 值（取逗号前的核数） |
| `apply_timeout_scale(qemu)` | 按 `AXBUILD_TEST_TIMEOUT_SCALE` 整数倍放大 QEMU timeout |
| `qemu_timeout_summary(qemu)` | 提取 timeout 信息用于日志 |

### 9.1 RootfsWritePolicy

QEMU rootfs 写入策略由 `tools/axbuild/src/rootfs/qemu/` 维护，而不是由 `test/qemu/boot.rs` 维护。系统运行层在 patch rootfs drive 时选择 `RootfsWritePolicy`。

| 策略 | 行为 |
|------|------|
| `Discard` | 移除全局 `-snapshot`，只给匹配的 rootfs drive 设置 `snapshot=on` |
| `Persist` | 拒绝全局 `-snapshot` 和 rootfs drive 上已有的 `snapshot=` 字段，允许 guest 写回 rootfs |

测试路径使用 `Discard`；Starry app case 默认使用 `Discard`，但可在 QEMU TOML 中显式声明 `rootfs_write_policy = "persist"`。旧的 `snapshot` 字段会被配置加载器拒绝，提示改用 `rootfs_write_policy`。

## 10. Host HTTP fixture

部分测试用例需要在 guest 内通过 HTTP 访问 host 提供的固定内容（如测试网络栈、下载逻辑）。QEMU TOML 中可声明 `[host_http_server]`：

```toml
[host_http_server]
bind = "127.0.0.1"
port = 0
body = "ArceOS local HTTP fixture\n"
# 或提供目录静态服务（支持 autoindex）
# dir = "host/wheels"
```

`HostHttpServerGuard`（`host_http.rs`）在 QEMU 启动前绑定监听，在 `Drop` 时停止：

- `bind_listener` 在端口被占用时按 50ms 间隔重试，最长 180s（`BIND_RETRY_TIMEOUT`）；
- `set_nonblocking(true)` + 10ms 轮询配合 `AtomicBool` stop 标志优雅退出；
- 支持固定 body（`body` / `body_byte` / `body_size`）和目录静态服务（`dir`，带 `/` autoindex）；
- body 写入设 30s per-write timeout（`BODY_WRITE_TIMEOUT`），防止慢 guest 阻塞服务器线程。

QEMU user-net 把 host 映射为 `10.0.2.2`，guest 通过该地址访问 host HTTP 服务。运行后可设置 `TGOSKITS_KEEP_QEMU_LOG=1` 保留 QEMU 日志，便于事后符号化。

## 11. 测试计时

`timing.rs` 在资产准备和运行阶段输出 `AXBUILD_TIMING:` 前缀的结构化计时行：

```text
AXBUILD_TIMING: scope=qemu-asset case=fs-basic phase=resolve-pipeline elapsed=1.234ms
```

`TimingStage::new(scope, fields)` 记录开始时刻，`finish()` 打印并返回耗时。字段以 `key=value` 形式附加，便于 CI 日志解析。`scope` 标识阶段（如 `qemu-asset`、`grouped-c`），`phase` 标识子步骤（如 `resolve-pipeline`、`cache-hit-copy`、`compile-total`）。

## 12. 子系统差异化钩子

Starry 和 Axvisor 通过 `CaseAssetConfig` 注入差异，共享框架不包含任何系统特有逻辑。ArceOS 不使用此机制（其 feature-based runner 独立处理资产）：

```rust
pub(crate) struct CaseAssetConfig {
    pub(crate) grouped_execution: GroupedCaseExecution,  // 分组执行归属
    pub(crate) script_env: CaseScriptEnvConfig,           // 脚本环境变量
    pub(crate) cache_env_vars: Vec<String>,               // 纳入缓存键的环境变量
    pub(crate) prepare_staging_root: fn(&Path) -> Result<()>,  // rootfs 解压后钩子
    pub(crate) prepare_guest_package_env: Option<GuestPackageEnvPrepareFn>,
}
```

| 子系统 | `prepare_staging_root` | `prepare_guest_package_env` | `cache_env_vars` | grouped marker 前缀 |
|--------|------------------------|-----------------------------|------------------|---------------------|
| Starry | DNS 注入 | APK 区域配置 | `STARRY_APK_REGION` | `STARRY` |
| Axvisor | 空操作 `\|_| Ok(())` | 无 | — | 不支持 `test_commands` |

Starry 的 `prepare_staging_root` 读取宿主 DNS 写入 staging `/etc/resolv.conf`，过滤 loopback 和 slirp 地址；`prepare_guest_package_env` 根据 `STARRY_APK_REGION` 重写 `/etc/apk/repositories`。`STARRY_APK_REGION` 同时出现在 `cache_env_vars` 中，因此切换区域会使 rootfs 缓存失效。
