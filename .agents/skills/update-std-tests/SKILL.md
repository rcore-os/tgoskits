---
name: update-std-tests
description: 审计并更新本 ArceOS 与 Starry 工作区的 各包 `Cargo.toml` 中的 `std_test_profiles`。用户提到标准库测试、允许列表、`cargo test` 验证、检查哪些软件包能通过宿主机测试、刷新测试套件，或要求准入新软件包时使用。本技能是维护标准库测试候选列表的主要流程。
---

# 维护宿主测试准入

本技能先审计 Cargo 元数据，再用项目入口验证候选包，维护 各包 `Cargo.toml` 中的 `std_test_profiles` 中的标准库测试允许列表。

## 测试分层边界

测试必要性、去重和 Rust 布局先按 `test-quality` 判断；不为进入允许列表而添加构造、参数回读或固定实例测试。再按被测语义选择执行环境并审计允许列表：

- `std` 只验证算法、数据结构、状态机、协议解析、错误转换和可确定性模型。测试可以使用局部数据夹具，但不得实现或依赖假调度器、假 IRQ、假 timer、假 SMP 或假设备来证明运行时语义。
- 只纳入快速、轻量的正确性测试。并发场景用通知和明确的状态转换控制时序，超时语义用可控时钟验证。基准放在 `benches/`，真实 ext4、FAT 和 axbuild 镜像兼容性用例通过 `cargo xtask test-fs-images` 手动运行。白名单配置不启用 `host-image-tests`，主 CI 不运行基准或镜像验证。
- 真实调度、阻塞/唤醒、IPI、IRQ、timer、SMP、affinity、上下文切换和目标指令必须通过 `tests/system/arceos/qemu/rust` 的 ArceOS QEMU case 验证。`ax-task`、`ax-runtime` 等启动依赖库不创建独立 axtest target。
- Starry kernel、Axvisor 和板卡专属行为使用 `cargo xtask ktest qemu` 或 `cargo xtask ktest board`；直接 axtest 依赖不会因为传递依赖而自动扩散。
- 系统整套的正式入口是 `cargo xtask test qemu --os <os> --arch <arch>` 或 `cargo xtask test board --os <os> --board <board>`。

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

为经核实的普通候选包写入显式默认组合（不会推断或添加特殊 feature）：

```bash
python3 .agents/skills/update-std-tests/scripts/std_test_candidates.py apply --repo-root /path/to/repo --packages pkg1 pkg2 pkg3
```

只预览修改，不实际写入：

```bash
python3 .agents/skills/update-std-tests/scripts/std_test_candidates.py apply --repo-root /path/to/repo --packages pkg1 pkg2 --dry-run
```

## 授权边界

遵守仓库 `AGENTS.md` 的授权与完成条件。用户已要求更新列表或添加通过测试的候选项时，连续完成审计、应用符合条件的通过项和验证，不再询问是否添加或继续。用户只要求审计时，交付候选清单即可，不修改包清单。

失败候选项默认不添加，并在结果中说明；只有用户明确选择加入失败项时才应用该选择。请求要求加入失败项但未明确软件包范围时，先展示具体候选与失败证据，再一次询问缺少的范围；已有明确选择不重复确认。

## 筛选策略

- 审计只读取工作区元数据，区分已准入、需要确认的候选和不适用默认组合的包。候选不代表测试通过。
- 宿主适配、目标限制和 `host-test` 需人工判断。禁止用 `cargo test -p`、`--no-run` 或零用例证明准入。需要受控试验时，在授权且隔离的候选版本中声明组合，通过正式入口验证，再决定是否保留。
- 详细筛选逻辑见 `references/filtering.md`。

## 声明标准库测试组合

准入和功能组合都由包自身的 `[[package.metadata.axbuild.std_test_profiles]]` 定义。不要使用旧字段 `std_test_features`。例如：

```toml
[[package.metadata.axbuild.std_test_profiles]]
name = "default"

[[package.metadata.axbuild.std_test_profiles]]
name = "render-only"
no_default_features = true
features = ["render"]
```

同一个包内组合名称和实际功能组合都必须唯一，`features` 中只能使用本包已声明且不重复的功能。省略 `features` 不额外启用功能，省略 `no_default_features` 则保留默认功能。没有声明就不准入；只执行列出的组合，需要保留默认测试就显式列出。增量筛选前也会校验所有准入包的配置；每个被选中的组合都必须实际发现测试且执行成功。

## 验证与交付

核验候选仍是工作区包，不是宏装配、裸机应用或仅目标架构可运行的软件包。只修改获授权的条目，检查 `git diff`。使用 `cargo xtask test --since <REF>` 时，包清单变化必须已提交，且应核对实际选择。只有在范围与授权允许时使用 `cargo xtask test` 跑全部准入包。工作区成员、目标、依赖或宿主行为变化时重新评估。

分别报告代码已准入、待确认、默认排除、实际通过及失败的包。提供每个已验证组合的退出码与实际测试数量；未执行或已知失败不能算通过。若用户只要求审计，直接交付候选和局限，不运行套件。

## 附带资源

- `scripts/std_test_candidates.py`：审计和应用脚本（位于 `.agents/skills/update-std-tests/scripts/`）。
- `references/filtering.md`：详细筛选策略。
