---
name: update-std-tests
description: 审计并更新本 ArceOS 与 Starry 工作区的 `tools/ci/std_crates.csv`。用户提到标准库测试、允许列表、`cargo test` 验证、检查哪些软件包能通过宿主机测试、刷新测试套件，或要求向测试表格添加新软件包时使用。本技能是维护标准库测试候选列表的主要流程。
---

# 更新标准库测试列表

本技能通过比较工作区软件包与宿主机完整 `cargo test` 结果，维护 `tools/ci/std_crates.csv` 中的标准库测试允许列表。

## 测试分层边界

测试必要性、去重和 Rust 布局先按 `test-quality` 判断；不为进入允许列表而添加构造、参数回读或固定实例测试。再按被测语义选择执行环境并审计允许列表：

- `std` 只验证算法、数据结构、状态机、协议解析、错误转换和可确定性模型。测试可以使用局部数据夹具，但不得实现或依赖假调度器、假 IRQ、假 timer、假 SMP 或假设备来证明运行时语义。
- 只纳入快速、轻量的正确性测试。并发场景用通知和明确的状态转换控制时序，超时语义用可控时钟验证。基准放在 `benches/`，真实 ext4、FAT 和 axbuild 镜像兼容性用例通过 `cargo xtask test-fs-images` 手动运行。白名单配置不启用 `host-image-tests`，主 CI 不运行基准或镜像验证。
- 真实调度、阻塞/唤醒、IPI、IRQ、timer、SMP、affinity、上下文切换和目标指令必须通过 `tests/system/arceos/qemu/rust` 的 ArceOS QEMU case 验证。`ax-task`、`ax-runtime` 等启动依赖库不创建独立 axtest target。
- Starry kernel、Axvisor 和板卡专属行为使用 `cargo xtask ktest qemu` 或 `cargo xtask ktest board`；直接 axtest 依赖不会因为传递依赖而自动扩散。
- ArceOS suite 的正式入口是 `cargo xtask arceos test qemu ...`，不是 `cargo xtask test arceos`。Starry suite 使用 `cargo xtask starry test ...`。

同一 crate 可以同时有 std 模型测试和 QEMU/axtest 集成测试；按独立行为与故障种类去重，上层只补充低层无法证明的真实装配或运行时行为。不能用 host 编译、fake runtime 或 shell prompt 替代目标运行时证据。

相关层级适配规则见 `arceos-test-adapter` 和
`starry-test-suit`。

## 工作流程

1. 运行审计，找出不在允许列表中的候选软件包。
2. 按下文授权边界确定候选范围，只应用已授权且符合筛选条件的软件包。
3. 按“验证”一节检查修改并报告结果。

## 命令

脚本位于 `.agents/skills/update-std-tests/scripts/std_test_candidates.py`。本仓库所有 Python 脚本都使用 `python3`。

输出 Markdown 格式的审计结果：

```bash
python3 .agents/skills/update-std-tests/scripts/std_test_candidates.py audit --repo-root /path/to/repo --format markdown
```

输出 JSON 格式的审计结果：

```bash
python3 .agents/skills/update-std-tests/scripts/std_test_candidates.py audit --repo-root /path/to/repo --format json
```

把软件包加入逗号分隔值文件：

```bash
python3 .agents/skills/update-std-tests/scripts/std_test_candidates.py apply --repo-root /path/to/repo --packages pkg1 pkg2 pkg3
```

只预览修改，不实际写入：

```bash
python3 .agents/skills/update-std-tests/scripts/std_test_candidates.py apply --repo-root /path/to/repo --packages pkg1 pkg2 --dry-run
```

## 授权边界

遵守仓库 `AGENTS.md` 的授权与完成条件。用户已要求更新列表或添加通过测试的候选项时，连续完成审计、应用符合条件的通过项和验证，不再询问是否添加或继续。用户只要求审计时，交付候选清单即可，不修改 CSV。

失败候选项默认不添加，并在结果中说明；只有用户明确选择加入失败项时才应用该选择。请求要求加入失败项但未明确软件包范围时，先展示具体候选与失败证据，再一次询问缺少的范围；已有明确选择不重复确认。

## 筛选策略

- 纳入：库软件包、只有二进制目标的示例软件包。
- 按名称排除：`axlibc`、`arm_vcpu`、`riscv_vcpu`、`axvisor`。
- 按失败特征排除：`invalid register`、`undefined symbol: main`，这两类表明软件包不兼容宿主机。
- 测试方式：普通包可完整执行 `cargo test -p <package>`，不使用 `--no-run`。有 `host-test` 或声明了 std profile 的候选包不由脚本以默认功能判定为通过，需在受控的准入验证中通过 `cargo xtask test` 执行所有声明组合。

详细筛选逻辑见 `references/filtering.md`。

## 声明标准库测试组合

CSV 只决定哪些包进入套件。要为准入包选择功能组合，在该包的 `Cargo.toml` 中按执行顺序声明 `[[package.metadata.axbuild.std_test_profiles]]`，不要使用旧的 `std_test_features`。例如：

```toml
[[package.metadata.axbuild.std_test_profiles]]
name = "default"

[[package.metadata.axbuild.std_test_profiles]]
name = "render-only"
no_default_features = true
features = ["render"]
```

同一个包内组合名称必须唯一，`features` 中只能使用本包已声明且不重复的功能。省略 `features` 不额外启用功能，省略 `no_default_features` 则保留默认功能。没有声明组合的准入包仍执行一次默认测试；有声明时，只执行列出的组合，需要保留默认测试就显式列出。增量筛选前也会校验所有准入包的配置；每个被选中的组合都必须实际发现测试且执行成功。

## 输出格式

候选项按下列顺序分组，并保持清楚分隔：

```text
## 通过测试的候选项（N）
- `package-name`（类型）- 路径 - 通过 cargo test

## 测试失败的候选项（N）
- `package-name`（类型）- 路径 - 错误消息

## 已排除的候选项（N）
- `package-name`（类型）- 路径 - 排除原因
```

## 验证

应用白名单修改后必须验证变更条目。`--since` 只检查已提交的软件包差异，单独修改 CSV 不会选中任何测试；如果同时修改并提交了对应软件包，可用增量入口并核对变更条目确实被选中。否则使用完整白名单入口验证：

```bash
cargo xtask test --since <REF>
cargo xtask test
```

如果用户选择加入已知失败软件包，明确警告允许列表包含当前失败项，整体验证可能无法通过。

应用 CSV 修改前先展示候选包、退出码和实际测试数量，核验每个条目仍是 workspace package，且不是零测试、宏装配、裸机应用或目标架构专属包；只应用授权范围内的条目，并检查 `git diff`。工作区成员、目标种类、宿主测试行为或依赖发生变化时重新运行审计。

完成时报告实际加入、排除和失败的软件包，以及验证命令和结果。已知失败项获准加入不等于验证通过；必要验证未完成时明确记录缺口。

## 附带资源

- `scripts/std_test_candidates.py`：审计和应用脚本（位于 `.agents/skills/update-std-tests/scripts/`）。
- `references/filtering.md`：详细筛选策略。
