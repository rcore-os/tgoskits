---
sidebar_position: 5
sidebar_label: "配置维护"
---

# CI 配置维护

`scripts/jenkins/checks/` 是本地测试与远端执行共用的命令清单。增加检查时先确认已有套件是否可以自动发现新用例。

## 1. 检查清单

目录决定检查所属的流水线。只有启用的 TOML 条目会进入执行计划。

### 1.1 文件与字段

| 目录 | 用途 |
|---|---|
| `common/` | 预检和配置验证 |
| `workspace/` | 工作区工具、Clippy、标准库测试 |
| `test-suit/` | ArceOS、StarryOS、AxVisor 日常检查 |
| `apps/` | 夜间功能检查 |
| `benchmarks/` | 夜间性能测量 |

每个 `[[check]]` 至少提供 `command`。长期维护的条目建议设置稳定的 `id` 和简短的 `name`。需要独立超时时指定 `timeout_minutes`。使用 `host.toml` 表示无需运行客户机，板测必须放入 `boards.toml`。

### 1.2 套件注册

`routing.py` 从可识别的单条命令推断系统、架构和测例。复合命令应显式提供 `suite` 和影响范围。板测使用一条启动命令，并通过 `--server "$OSTOOL_SERVER"` 传入服务地址。启用注释模板时要一并启用其 `[[check.suite]]` 子表。

## 2. 提交前验证

先核对本地选择，随后检查套件配置和执行器行为。

### 2.1 查看计划

运行 `cargo xtask ci test --list --include-board` 查看日常清单。夜间任务使用 `--group starry-apps`、`--group axvisor-nightly` 或 `--group benchmarks`。Jenkins 按检查 ID 调度任务。`std-tests` 在单个容器中执行，`cargo_jobs` 控制 Cargo 的编译并发。

### 2.2 执行校验

`python3 tools/ci/check_ci_routing.py` 检查各清单登记的套件和共享负载。使用 `python3 -m unittest discover -s scripts/jenkins/tests` 验证调度与归档。新硬件还需实际验证板型、服务和启动资源。
