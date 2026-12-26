# TGOSKits Jenkins CI 首次接入

部署架构、临时工作区、任务取消、清理策略和上线步骤见[持续集成与实体板测试方案](architecture.md)。

## 任务布局

安装 [Copy Artifact](https://plugins.jenkins.io/copyartifact/) 插件。主任务把计划和可信控制脚本归档到当前构建，五个子任务按父构建编号读取对应制品。已有任务升级时先刷新五个子任务的参数定义，再启动主任务。保留 `/TGOSKits/Common/tgoskits-ci` 路径和下表的文件夹层级。主任务只授权这五个子任务复制制品。Preflight 只授权同一文件夹下的 `tgoskits-ci` 复制制品。

[Job DSL 清单](../../jenkins/pipelines/jobs.groovy)声明 6 个子文件夹和 10 个独立任务。首次部署前先确认 SCM 分支能检出本版文件。可以在 Jenkins 根目录运行经过审核的 Job DSL，也可以手动创建同名文件夹和 Pipeline。控制器通过相对路径调用子任务，请保留表中的层级。

| TGOSKits 下的文件夹 | 任务名称 | 用途 |
| --- | --- | --- |
| Common | `tgoskits-ci`、`tgoskits-preflight`、`tgoskits-workspace` | 编排、静态门禁、工作区检查 |
| ArceOS | `tgoskits-arceos` | ArceOS |
| StarryOS | `tgoskits-starryos`、`tgoskits-starry-apps` | 系统检查和独立应用测试 |
| AxVisor | `tgoskits-axvisor`、`tgoskits-axvisor-nightly` | 系统检查和独立夜间回归 |
| Performance | `tgoskits-benchmarks` | 性能矩阵和报告 |
| System | `tgoskits-maintenance` | 检查磁盘与 Docker，定时维护 Git 和 Cargo 缓存 |

前九个任务的 Script Path 使用 [jenkins/pipelines/pipeline.groovy](../../jenkins/pipelines/pipeline.groovy)，维护任务使用 [jenkins/pipelines/system/maintenance.groovy](../../jenkins/pipelines/system/maintenance.groovy)。选择 Pipeline script from SCM，配置受信任的 Git 仓库和明确的分支，例如 `*/jenkins-test`。计划和测试任务保留完整历史。先依次初始化子任务，再初始化主任务。首次无参数执行只注册参数并标记 `NOT_BUILT`。手动运行维护任务会检查磁盘、预热并尝试修复 Git 参考仓库，跳过定时回收。

主任务固定提交后，按 [Jenkins 测试计划](pipeline/matrix.py)选择任务组。需要 Preflight 时必须成功才会继续。Workspace、ArceOS、StarryOS 和 AxVisor 随后并行。父任务的 JUnit 每项对应一个子任务，详细结果保存在子任务。手动运行子任务时留空 `PARENT_BUILD`，可用 `CHECK_ID` 精确筛选一项。Starry Apps 支持 `APPS`、`ARCHES` 和 `RUN_CLIPPY_ALL`。

当计划包含 `sync-lint` 时，Preflight 会保留执行该检查时编译的 `tg-xtask`。下游容器打印 `Using tg-xtask from Preflight` 表示已使用同一次主构建的工具。独立启动子任务、计划跳过 Sync lint 或镜像无法启动该工具时，检查仍可通过原有 `cargo xtask` 命令运行。无需新增全局变量或单独的准备任务。

StarryOS 每个架构的系统套件和内核测试分别调度。例如，`starry-qemu-riscv64` 运行系统套件，`starry-ktest-riscv64` 运行内核测试。增量计划选中系统套件的单个用例时，`also_run` 会把相同架构的内核测试纳入计划。同一次计划内只添加一次。手动指定 `CHECK_ID` 仍只运行指定检查。

所有触发方式下，[同组并行检查](../../jenkins/pipelines/pipeline.groovy)都会各自运行到结束。一项失败不会中断其他并行检查，任一必需检查失败仍会使整轮失败。Preflight 失败会阻止下游任务，主动取消和超时仍然生效。

[Preflight 清单](../../jenkins/checks/common/regression.toml)中的 `jenkins-tests` 在全量主 CI 和涉及 `jenkins/`、`scripts/jenkins/`、`.github/workflows/jenkins.yml` 或 `.github/workflows/reusable-jenkins-checks.yml` 的变更中运行。手动验证时，在 `tgoskits-preflight` 选择 `TEST_SCOPE=ci`、填写 `CHECK_ID=jenkins-tests`。本地等价命令为 `python3 -m unittest discover -s scripts/jenkins/tests -v`，使用临时仓库和本机模拟接口，无需 Jenkins 凭据或开发板。

同一份清单中的 `ci-config` 在全量主 CI 和相关路径改动时运行。它执行 [CI 路由校验](../test/check_ci_routing.py)，并检查 Jenkins 直接使用的 `ci_impact`、`ci_suite` 和 `ci_perf_report` 模块。原 GitHub 工作流保留完整的 `test_ci_*.py` 回归，其中包括需要 jq 的 GitHub 事件模拟和需要发送进程信号的网络脚本测试。

工作区仅用于 CI。每次检出前和任务结束时清空当前工作区，包括源码、`.git` 和编译产物。Git 参考仓库与 Cargo 下载缓存保存在工作区外。如需指定 Git 和 Cargo 缓存位置，在 Jenkins 节点上设置 `TGOSKITS_CACHE_DIR`，例如 `/srv/ci/cache/tgci`。确保 Agent 用户可写且路径在工作区外。省略时使用 `~/.cache/tgoskits-jenkins`。详见[缓存与清理](architecture.md#5-缓存与清理)。

### 自动创建与更新任务

[部署脚本](deploy.py) 默认只打印离线计划。第一次接入时先把同一版本的流水线和脚本发布到 `jenkins-test`。配置 `JENKINS_URL` 为控制器的 HTTPS 根地址或已建立的本地回环隧道地址，例如 `http://127.0.0.1:18080`。账号使用 `JENKINS_USER` 和 `JENKINS_API_TOKEN`，未设置时交互输入。部署账号需要查看和创建文件夹及任务、读取任务配置、启动构建和查询结果的权限，还要能读取 Jenkins 的插件列表、节点信息和维护任务归档的健康报告。

```sh
python3 scripts/jenkins/deploy.py --plan
python3 scripts/jenkins/deploy.py --check --schedules off
python3 scripts/jenkins/deploy.py --deploy --schedules off
```

`--check` 和 `--deploy` 启动时，[`target_revision()`](deploy.py) 通过 `git ls-remote` 读取 `jenkins-test` 已发布的提交，整个命令使用同一个目标 SHA。运行这两条命令的机器需要能访问 GitHub 和 Jenkins。`--plan` 仍可离线运行。

`--check` 只读取远端。退出码 0 表示当前检查全部通过，2 表示需要处理配置、节点或巡检状态，1 表示读取或验证失败。`preflight()` 核对必需插件、八个 Agent 的在线状态、`linux` 标签以及每个 Agent 的四个 Executor。执行器数量偏离四个时会产生告警。同一任务出现重名参数时，检查和部署都会报出任务及参数名称并停止。请先在 Jenkins 删除重复定义，再执行检查。

`--deploy` 要求八个指定节点中至少有一个在线、带有 `linux` 标签且配置了至少一个 Executor。执行器暂时忙碌不影响预检。没有可用节点、必需插件未启用或维护任务正在排队、运行时，脚本在写入前以退出码 2 停止。只更新普通任务时允许部分节点离线。如果本次部署需要创建、刷新或重新运行 Maintenance，每个指定节点都必须在线、带有 `linux` 标签且至少有一个执行器，否则在写入任何任务前停止。脚本不会安装插件或更改节点配置。

预检通过后，[`main()`](deploy.py) 先补齐文件夹，再确认 Maintenance 巡检通过，随后更新日常子任务、夜间任务和 CI 总控。巡检失败时，后续任务保持原样，已创建的文件夹和维护任务会保留。

`--deploy` 会写入 Jenkins。先把 Jenkins 全局变量 `TGOSKITS_SCHEDULES` 设为预期值，启用时两条命令都传 `--schedules on`。该参数用于核对计时配置，不会改写 Jenkins 全局变量。发布前脚本核对本地分支、提交及 Jenkins 目录状态。

[部署脚本](deploy.py)的 `inspect_job()` 核对任务来源、参数、定时表达式、历史保留策略、串行设置和主任务的 Copy Artifact 授权清单。来源不符或已禁用的任务需要人工核查。如果任务 XML 中还配置了 SCM 轮询、Webhook 等非计时触发器，脚本会在写入前停止，列出任务和触发器类型，保留现有配置。配置差异显示为 `refresh`，已注册参数的测试任务必须使用 Jenkins 内置的字符串参数 `EXPECTED_SHA`。其他类型可能转换注册标记，脚本在提交构建前会停止。类型正确时通过 `EXPECTED_SHA=register-only` 刷新 [properties()](https://www.jenkins.io/doc/pipeline/steps/workflow-multibranch/#properties-set-job-properties)，预期结果为 `NOT_BUILT`。脚本回读配置并保留任务历史，回读不符时停止。

在 Jenkins 的 Git 配置中，保留一个远端，名称留空或填 `origin`。Refspec 留空即可，也可以显式填 `+refs/heads/*:refs/remotes/origin/*`。流水线从 `origin/jenkins-test` 读取控制脚本，还要检出同仓库 PR 的源分支。若远端名称或抓取范围不符，部署脚本会在写入前报错，保留原任务配置。

`sync()` 单独核对维护任务的最近一次构建。配置一致时，只有最近一次构建的开始时间距今不足 24 小时、结果为 `SUCCESS`、八份 `health-<节点名>.json` 的节点名与 `audit_sha` 全部匹配、分级字段有效且没有阻断项时，才可能复用本次巡检。每份报告还必须提供布尔值 `host_check`，每台宿主机恰好一份为 `true`，且该报告的 Git `reference` 必须与目标 SHA 一致。通过以上检查才显示 `unchanged`。尚无构建、时间戳缺失或异常、巡检过期、上次未通过、报告缺失或版本不符时显示 `recheck`。任意新提交都会改变目标 SHA。任务已排队或正在运行时显示 `busy`。

`--deploy` 对 `recheck` 只发起一次手动巡检。[`audit_matches()`](deploy.py) 按这次请求分配的构建号回读报告。若执行期间分支更新，巡检检出了其他提交，即使构建成功，部署验证也会失败。核对目标 SHA 和报告后重新执行 `--check`。手动巡检不会执行定时清理，若上次失败发生在清理阶段，还需查看下一次定时任务的结果。

### 并发、超时和历史保留

主任务和五个常规子任务允许不同 PR 并发执行。同一 PR 的旧请求由 GitHub 工作流取消。手动重复提交会生成多个构建。应用、夜间回归、性能测试和维护任务各自串行。

| 范围 | 超时（分钟） |
| --- | ---: |
| GitHub 桥接任务 | 270 |
| 主任务、应用、夜间回归、性能测试 | 240 |
| Preflight 子任务 | 75 |
| Workspace 和三个系统子任务 | 150 |
| 单项默认值 | Preflight 30，板测和 ArceOS 60，应用和夜间回归 120，其余 90 |

`timeout_minutes` 只计单项命令的运行时间。Preflight 可配置 1 到 60 分钟，其余可配置 1 到 120 分钟。节点排队、代码检出、制品传输和结果汇总占用流水线总预算，可能提前耗尽总时间。任务中断时会尝试生成失败报告并保留中断状态，节点失联时无法保证归档。各任务采用 Jenkins 构建丢弃策略，按 14 天、最近 30 次构建和最近 10 次构建的附件进行保留，Jenkins 自身保护的记录除外。

### 在构建页面查看增量报告

打开主任务对应构建的 Artifacts，进入 `target/jenkins/report/`。独立触发的子任务也生成自己的报告。

| 文件 | 用途 |
| --- | --- |
| `impact.json` | 查看提交、筛选策略、增量分析结果、回退原因与数量 |
| `selected-checks.json` | 查看选中的执行项、来源模板、系统和命中原因 |
| `skipped-checks.json` | 查看未选中的模板和跳过原因 |
| `matrix.json` | 固定当前构建的执行计划，供子任务使用 |

在子任务的 `target/jenkins/checks/<检查 ID>/` 下查看 `test.log` 和 `report.xml`。进入检查工作区后，如果源码检出、计划恢复、必需工具恢复或检查初始化失败，JUnit 会显示 `preparation` 失败。简短日志包含失败阶段和节点，详细错误见该阶段的 Jenkins 控制台。排队时尚未分配工作区、节点失联或构建取消时，可能没有单项报告。

测试已经失败、超时或取消时，后续 JUnit 发布、日志归档或工作区清理异常会在控制台追加告警，并保留原始异常。测试成功后若这些必要步骤失败，任务仍会失败。StarryOS Benchmark 的 Build xtask 必须先成功保存工具，才会发布通过的 JUnit。保存失败时，JUnit 将失败项标为 `delivery`，摘要显示 `xtask stash failed`。Preflight 提供的工具仍是可选优化，传递失败时下游使用 `cargo xtask`。

一个模板可能展开成多个执行项。报告描述计划，实际结果以 JUnit 为准。不要把凭据直接写入命令，执行计划包含原始命令。

在 `impact.json` 中，`identity.SINCE_REF` 保存触发时提供的基准提交，`merge_base` 记录 Git 找到的唯一合并基准。分支推送改写历史时，`fallback` 显示 `non-fast-forward push`。无法确定唯一合并基准时，报告显示 `missing or ambiguous merge base`。这两种情况都执行全量主 CI，继续复用宿主机的 Git 对象。

查看 Clippy 的实际基准时，在 `matrix.json` 中查找 `clippy` 的 `since` 字段。即使 `strategy` 为 `full`，Clippy 也会按这个基准筛选软件包。手动运行默认比较当前提交与第一父提交，要覆盖多次提交，可在 Jenkins 的 `SINCE_REF` 中填写这批改动之前的完整提交 SHA。基准为空时，`--fallback-full` 会检查整个工作区。普通推送或强推没有匹配的 PR 时，桥接脚本用 `actions: read` 核对同分支旧提交的 Jenkins 工作流结果。普通推送的前一提交已通过时沿用增量计划。若前一提交没有成功记录，则从同分支近期成功的 Jenkins 推送中寻找更早的提交。找不到时，优先使用通过原 GitHub CI 的 `dev` 分叉点。如果分叉点尚未通过，就核对最近成功的 `dev` 提交是否为它的祖先。后备候选仅用于 Clippy，其他检查仍使用完整矩阵。对于非快进推送或后备候选，核对通过且合并基准唯一时，`impact.json` 记录 `clippy_tree_base`，Clippy 通过 `--since-tree` 比较两次提交。执行节点找不到旧提交时回退到全工作区。上线时需要更新主任务的参数定义，`CLIPPY_TREE_BASE` 由桥接脚本填写。

每个已生成报告的检查会尝试在同目录写入 `metrics.json`。`docker_image_id` 记录启动器在本机解析出的 Docker 镜像 ID，未解析时为 `null`。重跑时可比较两次记录，确认相同标签是否指向相同镜像。这个 ID 与配置中使用的镜像仓库摘要用途不同。其中 `queue_seconds` 记录当前检查等待执行器的时间，`checkout_seconds` 包括控制脚本准备和源码检出，`command_seconds` 包括容器启动、编译和执行。日志能识别时，`cargo_reported_seconds` 列出 Cargo 各次完成耗时，`sccache_hit_rate` 为命中次数除以命中与未命中次数之和。缺少样本时用空列表或 `null`，这些指标不参与通过判定。

按 `node` 和 `check` 对照同一次构建中各检查的资源消耗。标准和 LVZ 容器在退出前由 [container_usage()](pipeline/run_check.py) 读取独立 cgroup v2 的计数器。`cpu_seconds` 是所有进程累计的 CPU 秒数，`memory_peak_bytes` 是内存峰值，`io_stall_seconds` 是至少一个任务因 I/O 停顿的累计秒数。容器被强制停止、未提供独立计数器或使用 NixOS 入口时，相应指标可能为 `null`。

Workspace 的 Clippy 使用 `--jobs 4`，在同一容器内同时执行最多 4 项检查。每个 worker 使用独立的构建目录，会增加磁盘和内存占用。夜间 Starry Apps 的 Clippy 仍逐项检查。

每完成一项检查，GitHub 日志显示进度、包名、结果、耗时和 worker 编号。Jenkins 的 `metrics.json` 在收到进度记录后生成 `clippy` 字段。`completed` 和 `total` 分别表示已完成和计划检查数，失败后可能有未分发的检查。`workers` 表示启动的 worker 数量，`worker_ms` 按编号累计每个 worker 已完成的检查耗时。`slowest` 列出耗时最长的 10 项，`check` 对应原计划序号。`disk_bytes` 记录结束时 `target/clippy-workers` 的磁盘占用，无法读取时为 `null`。检查可并行执行，比较实际耗时请使用 `command_seconds`。

性能任务的 `metrics.json` 还记录 `host_load.start`、`host_load.end` 和 `host_load.cpus`。前两项分别是启动容器前和生成报告时的宿主机 1、5、15 分钟平均负载，最后一项是宿主机逻辑 CPU 数量。可对照同一台机器的多轮结果判断负载干扰，采样值不能代表整个测试期间的峰值。

日常和夜间 Clippy 默认每个 Cargo 进程最多并行 4 个构建任务。如果节点设置的 `CARGO_BUILD_JOBS` 更小，沿用更小的值。只有想单独覆盖这一设置时，才需要把 `TGOSKITS_CLIPPY_JOBS` 设为正整数。它只控制单个 Cargo 进程的并发度，不改变检查数量。

需要限制其他检查的编译并行度时，在 Jenkins 节点的环境变量中将 `CARGO_BUILD_JOBS` 设为正整数，例如 `4`。报告中的 `requested_cargo_jobs` 记录请求值。标准和 LVZ 容器的每个 Cargo 构建都会收到这个值。删除变量即可恢复默认设置。对比不同设置时，可按[并发与容量](architecture.md#12-并发与容量)记录同一批检查的耗时。

### 节点检查

维护任务的 `Fetch audit files` 阶段使用 Agent 上的命令行 Git 和 `git sparse-checkout` 获取巡检文件。该阶段共用 10 分钟预算，首次失败后最多重试一次。如果日志在 `Audit revision` 出现前中断，先检查该节点的 Git 访问和传输日志。两台主机随后并行维护。定时巡检先并行回收同机各节点的旧工作区，再开始共享缓存维护。工作区释放因锁竞争返回 75 时，原节点每隔 30 秒重试一次，最多两次。手动巡检只列出旧工作区。每次节点排队和执行共用 10 分钟。部署脚本给手动巡检预留 1,900 秒，包含排队和回读时间。等待超时后先按队列号确认任务状态。

定时维护期间，Git 仓库有活跃工作区或锁被占用时，先完成其他缓存维护和节点探测，再释放执行器，间隔 30 分钟补跑 Git，最多两次。可在 Artifacts 的 `pending/` 目录查看首次探测结果。以根目录的 `health-<节点名>.json` 为最终报告。最终报告仍有 `git_pending=true` 或缺失时，请检查原节点的维护日志，待空闲后重新巡检。

手动运行 `tgoskits-maintenance`，在 Artifacts 中查看八份 `health-<节点名>.json`。各节点检查 Docker、三种镜像和 OSTool 板型。巡检按主 CI 板测命令中的 `--board` 或 `--board=...` 汇总板型。板测命令指定的系统必须与流水线一致。巡检只在 `test-suit` 下对应系统的目录中查找板型，其他系统的同名配置不能替代缺失的配置。同一宿主机的四个 Agent 独立巡检，首个完成工作区租约检查的节点执行一次共享维护。该节点异常退出时，其余节点仍可归档各自的报告。该节点的报告包含 `host_check=true`，它还会启动本地镜像检查 QEMU 版本，检查工作区与缓存分区、Git 参考仓库及 Cargo 缓存用量。Btrfs 需要安装 `btrfs-progs`。容量、inode 或 Btrfs 元数据使用率达到 80% 时告警，达到 90% 时阻断部署。巡检不申请板卡，不自动下线节点。

每个 Agent 在本地标准镜像内以读写方式打开 `/dev/kvm`，调用 `KVM_GET_API_VERSION`。部署时八份报告均须包含整数 `kvm_api=12`。旧报告缺少该字段时需要重新巡检。这项检查不创建虚拟机，嵌套虚拟化和并发稳定性仍由实际运行验证。

同一次巡检的八份报告应具有相同的 `audit_sha`。维护任务比较同一宿主机内各节点的 `docker_daemon` 摘要，并在全部节点间比较三种镜像的 ID。同机 Docker 守护进程不同、两台主机共用同一守护进程、标准镜像或 LVZ 镜像缺失或版本不一致时，构建会标记为 `UNSTABLE`。NixOS 镜像缺失或版本不一致只告警。按日志中的节点名比较报告，确认需要更新的主机。巡检不会自动拉取容器镜像。定时巡检会等待各节点的工作区检查结束。节点排队超时后，保留该节点工作区和引用，只让通过工作区检查的节点继续巡检。缺失报告会阻止部署复用本轮结果。若同机全部节点都不可用，该主机维护失败。手动取消会停止流水线。

部署脚本独立核对八份报告中的 `docker_daemon`、`standard`、`lvz` 以及两个镜像的引用。Docker 守护进程摘要同机必须一致，跨主机必须不同。标准镜像和 LVZ 镜像的 ID 均须为 `sha256:` 加 64 位小写十六进制字符，同一种镜像在八个节点上的引用和 ID 必须分别一致，标准和 LVZ 镜像不能指向同一个 ID。每台宿主机在标准镜像中运行 `qemu-system-loongarch64 --version`，在 LVZ 镜像中运行 `/opt/qemu-lvz/bin/qemu-system-loongarch64 --version`。`standard_qemu` 和 `lvz_qemu` 分别记录输出首行，只验证程序能启动。部署要求两项记录都存在，并拒绝仍标记为 `git_pending=true` 的报告。字段缺失、格式错误或比对失败时，旧报告不能复用，新巡检不能通过部署验证。

部署脚本逐节点输出 `ERROR` 和 `WARNING`。巡检失败时，脚本会尝试读取对应构建的报告，单个节点读取失败不影响其他节点的诊断。报告中的 `blockers` 会使巡检标记为 `UNSTABLE`，部署仍要求巡检结果为 `SUCCESS`。`warnings` 供管理员排查，不阻断部署。例如，OSTool 服务无法查询会阻断部署，查询成功但缺少部分板型只告警。巡检只查询已注册板型，不验证板卡在线状态。[`health.py`](runtime/health.py) 把 `docker system df` 输出写入宿主机报告的 `docker_usage`，该统计失败只告警，磁盘使用率仍按阈值独立判定。镜像版本差异见 Maintenance 控制台。

两份 `host_check=true` 报告中的 `reference` 应与 `audit_sha` 一致，表示参考仓库能解析本次提交。`reference_kib` 和 `cargo_kib` 分别记录两种缓存的磁盘占用，单位为 KiB。`git_cache.active` 是有效借用引用数，`git_cache.unresolved` 是 Git 未识别的活动引用目录项数，`git_cache.runs` 是保留的构建记录数，`git_cache.last_gc_unix` 是上次成功回收的 Unix 时间戳，首次回收前为 `null`。

[资源检查](runtime/resources.py) 会在计划和检查阶段读取工作区与缓存分区的空间和 inode 使用率，在 Btrfs 上还检查元数据使用率。任务和巡检共用 [`disk()`](runtime/resources.py)，按未舍入的最高使用率判断。80% 起提示，85% 起尝试清理过期或超出预算的空闲缓存，同一主机五分钟内最多一次。清理后仍达 90% 时阻止常规检查启动，仍达 95% 时计划和自检也会失败。维护任务仍可运行。此策略不修改节点在线状态，也不终止正在运行的检查。

维护任务在每台宿主机上运行一次 [`resources.py maintain`](runtime/resources.py)，先检查 Cargo 下载、sccache 和 Zephyr 源码，再预热固件和镜像索引。手动巡检预览待回收目录，定时任务追加 `--delete-expired` 执行回收。任务启动前因磁盘压力触发的清理只处理本地文件，不发起下载。

回收后仍有超额占用时，巡检报告剩余超额量，维护任务标记为 `UNSTABLE`。预览按可回收量估算剩余超额量。使用中的文件和受保护文件继续保留。缓存路径检查异常时，健康报告会记录告警，其他探测继续执行。

各类缓存独立巡检。一类缓存配置错误时，其他缓存仍会继续维护。它们共用 [`evict_idle()`](runtime/cache.py) 的过期和超预算回收规则。如果 `du` 无法统计下载目录，或 Docker 无法确认目录是否被挂载，脚本会保留对应目录，继续检查其他目录。维护任务遇到错误会标记为 `UNSTABLE`。任务启动时以清理后重新读取的磁盘和 inode 使用率决定是否放行。

### 固定 Docker 镜像版本

默认继续使用两台宿主机上已有的 `latest`。需要固定版本时，在 Jenkins 全局环境变量中分别设置 `TGOSKITS_STANDARD_DIGEST` 和 `TGOSKITS_LVZ_DIGEST`。两个值独立生效，格式均为 `sha256:` 后接 64 位小写十六进制数。使用镜像仓库摘要，避免误填 Docker 本地镜像 ID。

在两台宿主机上通过 Agent 实际使用的 Docker 服务读取摘要。以下命令适用于 tgci 的 Rootless Docker。

```bash
sudo -u tgci docker -H "unix:///run/user/$(id -u tgci)/docker.sock" \
  image inspect --format '{{json .RepoDigests}}' \
  ghcr.io/rcore-os/tgoskits-container:latest \
  ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest
```

升级前确认两台主机都已缓存目标仓库的对应摘要，再更新 Jenkins 变量并手动巡检。检查报告的 `standard_reference`、`lvz_reference` 和实际镜像 ID。主任务将镜像引用写入 `matrix.json`，各子任务沿用该计划。指定的镜像缺失时任务直接失败。回退时恢复原摘要或清空变量以使用本地 `latest`，再运行巡检。启动器将镜像引用解析为本机 ID 后，按该 ID 启动容器。使用 `latest` 时，若管理员在任务排队期间更新标签，后续启动的任务可能使用不同的镜像。

### AxVM 的 Zephyr 客户机缓存

AxVisor 检查的 `suite` 声明了 AArch64 的 `axvm` / `vcpu_runtime` 时，受信任构建会自动使用[客户机输入清单](../../virtualization/axvm/tests/guests/virq/inputs.toml)。无需添加 Jenkins 全局变量。每台宿主机首次执行时按需准备，后续执行器共享以下只读挂载。

- `assets/sources/<提交>/source` 保存深度为 1 的检出。宿主机检查提交号、工作树和 Git 对象完整性，发现损坏时在临时目录重新拉取并验证，再替换空闲副本。健康报告的 `zephyr_kib` 单独统计占用。定时维护回收空闲超过 14 天且没有租约或容器挂载的版本。
- `assets/blobs/<SHA-256>/data` 保存 ARM GCC 压缩包，和系统镜像共享容量预算。容器校验压缩包后在自己的工作区解压。Python 虚拟环境和编译产物也归该工作区所有。

PR 不挂载这两项。宿主机无法准备某一项时，客户机脚本自行获取该项并校验，其他可用缓存仍可使用。维护任务不提前下载这两个大文件。

### 自动缓存固件和镜像

[输入准备脚本](runtime/input_cache.py)负责确定测例需要的固件和镜像，给容器提供只读副本或本地下载服务。[文件缓存](runtime/blob_cache.py)按 SHA-256 复用文件，统一处理下载、校验、重试和占用空间。新宿主机将资源统一放在 `$TGOSKITS_CACHE_DIR/assets/` 下。

[版本管理脚本](runtime/asset_store.py)为每个镜像的架构和名称保留一个当前入口 `images/<arch>/<name>`。固件、工具链和源码分别使用 `firmware/<文件名>`、`toolchains/arm-gcc` 和 `sources/zephyr`。下载和校验成功后才切换链接。仍有任务读取的旧版会等到释放后再回收。多个名称共用同一份文件时，最后一个引用消失后才能删除。重跑指定旧版镜像的任务只临时使用旧版。固件、ARM GCC 和 Zephyr 使用控制快照所属构建的启动时间决定更新顺序。排队较久的旧子任务仍可读取自己指定的版本，无法覆盖较新构建已发布的入口。回收文件后，维护任务把原链接改名为 `.evicted-<名称>`，保留发布时间和目标摘要。该标记不占用资源文件的空间，也不阻止回收。相同构建可以恢复同一版本，更新的构建可以发布新版本。

已有宿主机继续使用原有的资源目录，避免移动正在挂载的文件。如需统一路径，在首次运行新版前暂停该宿主机上的任务，等容器和维护任务结束后，把 `inputs`、`inputs-v1` 和 `zephyr-v1` 分别移到 `assets/metadata`、`assets/blobs` 和 `assets/sources`。只迁移存在且目标尚未创建的目录。原有未关联名称的文件仍按容量和空闲时间回收。

[维护任务](../../jenkins/pipelines/system/maintenance.groovy)在每台宿主机上选一个节点，按所检出提交的清单预热固件并刷新镜像索引。直接运行 Jenkins 也能按需补齐资源。首次下载需要宿主机能访问上游。[维护脚本](runtime/input_cache.py)会逐项核对固件和索引。若驱动清单缺失或无法解析、固件不齐或没有可用的镜像索引，控制台会用 `Missing build inputs` 列出缺项，Jenkins 将本次维护标记为 `UNSTABLE`。已校验的固件和有效期内的索引可以离线复用。

| 资源 | 获取和校验 | 在任务中的使用方式 |
|---|---|---|
| AIC8800 固件 | [firmware_manifest()](runtime/input_cache.py) 与[驱动构建脚本](../../drivers/net/aic8800/build.rs)共用 [firmware.sha256](../../drivers/net/aic8800/firmware.sha256) 中的仓库、固定提交和 SHA-256。维护任务会预热缓存，也可以从 `assets/metadata/aic8800/` 导入本地文件 | 已校验的文件以私有副本只读挂载到 `/tmp/aic8800`。仅非 PR 构建可向宿主机请求缺少的文件 |
| 镜像索引 | [registry()](runtime/input_cache.py) 合并 tgosimages 默认索引和子索引，按名称与版本保留第一条。每 24 小时刷新，遇到 HTTP 429 遵守共享等待期，其他刷新失败后等待 5 分钟再试 | 刷新失败时只复用距上次更新未满 7 天且校验通过的旧索引。限流期间没有可用索引时，容器通过本地服务查询。其他情况下没有可用索引时，沿用工具默认配置。写入索引时空间或配额不足会阻止容器启动 |
| 镜像压缩包 | [open_blob()](runtime/blob_cache.py) 在首次请求时下载，按 SHA-256 加锁并校验，通过后原子替换。再次使用前重新校验，损坏后重新下载 | [容器内的镜像服务](runtime/docker_run.py)只向宿主机请求当前索引中已有的摘要。[axbuild](../axbuild/src/image/storage.rs)继续校验并独立解压 |

[容器启动脚本](runtime/docker_run.py) 为标准、LVZ 和 NixOS 测试容器统一准备固件。新增检查无需登记测例 ID。计划生成阶段跳过固件准备。

PR 检查由宿主机按 `CONTROL_DIR` 中的可信清单筛选并校验已有固件，复制后立即释放缓存读锁。容器只能读取本次检查的副本，不能访问共享输入目录或宿主机下载服务。若缓存缺失、文件损坏或 PR 更新了固件版本，容器内的驱动仍按自己的清单校验并按需下载，可能遇到上游限流。可以先运行维护任务预热可信清单中的固件。

固件和系统镜像分开准备。Preflight、Workspace、基准测试准备阶段、Starry Apps 的 `host.toml` 检查和 NixOS 专用容器只准备固件，不启动系统镜像服务。

[mount_inputs()](runtime/input_cache.py) 为带有固件清单的受信任构建设置 `AIC8800_FIRMWARE_OFFLINE=1`。已有可用文件时设置 `AIC8800_FIRMWARE_DIR=/tmp/aic8800`，缺文件时通过 `AIC8800_FIRMWARE_SOCKET` 提供该任务专用的 Unix 套接字。如果清单有效但宿主机准备固件失败，容器内的驱动可以按需下载。磁盘空间或配额不足、清单无效时仍保持离线。已启动的固件服务返回下载错误时，驱动也不会绕过共享限流。无需修改 Jenkins 全局变量。启动检查时只读取现有固件，其他任务正在下载的文件也按缺项处理。纯 Python 自检即使遇到空缓存也不会请求固件。

回放尚未引入 `firmware.sha256` 的旧驱动提交时，宿主机仅按可信清单提供已校验的副本，保留旧驱动自己的下载策略。受信任构建在启动时一次性读取工作区和控制快照的固件清单。任一清单解析失败时，宿主机不会使用部分条目，容器保持离线。维护任务遇到无效清单会报告失败。

实际编译 `aic8800` 时，[构建脚本](../../drivers/net/aic8800/build.rs)依次校验已有构建产物、挂载目录和源码内的固件。只有仍然缺失的文件才会触发请求。[firmware_server()](runtime/input_cache.py) 只接受启动时记录的缺项摘要，由宿主机查缓存或下载。构建脚本再次校验收到的内容，失败时报告文件名并退出。未启用离线模式的本地构建保留原来的下载行为。

多个任务发现同一文件缺失或损坏时，会先释放读锁，再通过 `writer` 文件选出一个下载或修复任务。[open_blob()](runtime/blob_cache.py) 在写锁转为读锁期间锁住缓存根目录，防止清理任务在首次读取前删除文件。随后多个任务可以同时读取这份文件。

巡检先校验并锁住当前驱动清单里所有仍有效的固件，再补齐缺项并清理缓存。即使断网，超过 14 天未使用但仍在清单里的有效固件也会保留。若清单缺失或无法解析，巡检会报告异常并跳过这次输入缓存清理。

磁盘或 inode 使用率达到 85% 时，宿主机会尝试运行 [pressure_sweep()](runtime/input_cache.py)。这次清理和每次下载前的空间检查使用相同的固件保护规则。[firmware_snapshot()](runtime/input_cache.py) 从[流水线脚本快照](../../jenkins/pipelines/pipeline.groovy)读取固件清单，源码检出前也能识别需要保留的文件。PR 只使用这份可信清单，其他构建还会保护当前工作区清单里的固件。没有可用清单或解析失败时，磁盘压力清理只回收无人写入的临时文件。

[mount_inputs()](runtime/input_cache.py) 在启动容器前记录受保护的固件摘要。镜像下载即使需要腾出空间，也会跳过这些固件。非 PR 任务还会对已缓存的工作区固件持有共享读锁，防止使用其他版本清单的并发任务将其删除。任务退出时释放读锁。其余文件不足以满足空间预留时，镜像服务返回 HTTP 507。

工作区已有 `tmp/axbuild/.image.toml` 时，宿主机跳过默认镜像索引和镜像服务，仍会准备固件。PR 检查也不挂载镜像服务。

使用默认镜像服务时，[archive_server()](runtime/input_cache.py) 为每次检查固定一份索引。容器通过同一个只读挂载的 Unix 套接字 `/tmp/jenkins-archive.sock` 获取索引和对应压缩包，无需单独挂载索引文件。[image_registry()](runtime/docker_run.py) 在容器内通过回环地址向 axbuild 提供 HTTP 接口。任务结束后关闭服务并移除临时配置。宿主机按摘要复用压缩包，每个工作区独立保留可写镜像，具体更新规则见[镜像管理](../../docs/docs/build/image.md#更新规则)。

[launch()](runtime/docker_run.py) 在准备固件前开始处理取消信号。准备期间收到 `SIGTERM`、`SIGINT` 或 `SIGHUP` 时，启动脚本会中断下载或锁等待，释放已取得的锁并清理本次任务的临时副本。强制终止进程的 `SIGKILL` 无法触发这些清理步骤。

Docker 启动后，[run_container()](runtime/docker_run.py) 只使用本次调用的 `--cidfile` 中的完整容器 ID。[stop_container()](runtime/docker_run.py) 按该 ID 请求停止，再用 `docker ps -a` 确认容器已自动移除。查询失败或仍能查到容器时，脚本最多执行三轮停止和核对。若三轮后仍无法确认，日志会给出容器 ID，便于在对应宿主机上核查。若始终未读到完整 ID，取消时会告警。

宿主机访问 `raw.githubusercontent.com` 收到 HTTP 429 时，[open_raw()](runtime/blob_cache.py) 按 [Retry-After](https://www.rfc-editor.org/rfc/rfc9110.html#section-10.2.3) 的秒数或日期计算下次请求时间，在日志里显示 UTC 时间。响应头缺失、无效或时间已到时，默认等待 60 秒。同一宿主机上的检查和维护任务通过 `assets/metadata/raw-github/retry-until` 的修改时间共享这个期限，期间可以使用已有缓存和本地固件。到期后的下次请求会重新尝试。若检查因缺少固件失败，可在到期后运行 `tgoskits-maintenance` 核对两台主机，再重跑失败的检查。

限流记录写入失败时，当前进程会记录告警并在内存中保留等待期限，其他进程可能无法读取该期限。若启动检查时没有可用的默认镜像索引且仍在限流期，[容器内的镜像服务](runtime/docker_run.py) 会向宿主机查询。等待期内返回 HTTP 429 和剩余秒数，到期后的下一次索引请求会尝试刷新。刷新成功后，[archive_server()](runtime/input_cache.py) 为该任务固定索引，后续镜像下载继续走宿主机缓存。

宿主机下载遇到其他网络故障、内容截断或 SHA-256 不匹配时，同一摘要的请求共用等待期，镜像压缩包等待 10 秒，固件等待 60 秒。只有实际下载失败才重新计时。镜像服务在等待期间返回 HTTP 503，容器按 [axbuild 的重试策略](../axbuild/src/support/download.rs)继续请求本地服务。等待期过后，第一个获得写锁的请求重试下载。

健康报告中的 `inputs_kib` 记录 `$TGOSKITS_CACHE_DIR/assets/blobs/` 的磁盘占用。宿主机按固件、镜像压缩包、ARM GCC 压缩包和未完成下载的文件大小计算预算，默认 20 GiB，可用正整数 `TGOSKITS_INPUT_CACHE_GIB` 调整。定时巡检和磁盘压力清理会回收空闲超过 14 天或超出预算的文件。索引保存在 `assets/metadata/images.toml`，不参与这项回收。

手动巡检 [maintain(delete=False)](runtime/input_cache.py) 会补齐缺失固件并按需刷新镜像索引，对回收项只做预览。手动和定时巡检都会校验固件版本入口和回收标记。手动预热只写入按摘要存储的文件，保留当前版本入口。发布入口失败时保留已校验的文件，后续可以直接重试发布。下次正常构建或定时维护校验通过后才切换入口并回收空闲旧版本。若已有 `part` 或 `images.part`，巡检使用独立的临时文件，校验成功后才替换正式文件。即使下载失败，原有的临时文件也会保留。固件新旧两份临时文件都占用缓存预算。

[下载前的空间检查](runtime/blob_cache.py)同时考虑缓存预算和所在分区的可用空间，保留至少 10% 的分区容量。已知文件大小时一次预留，未知时按块预留。普通下载会在检查空间前清理同一摘要下已中断的下载。

定时巡检、磁盘压力清理和普通下载预留空间时，[inventory()](runtime/blob_cache.py) 在缓存根目录锁的保护下，尝试取得每个有临时文件的条目的共享锁。若有任务正在写入，清理会跳过该条目。若只有任务在读取已校验的固件，清理可以回收同目录下的旧 `part` 文件。删除完整文件仍需独占锁，无法确认固件清单时保留完整文件。

缓存目录的修改时间记录最近一次使用时间。清理临时文件后，[inventory()](runtime/blob_cache.py) 会恢复原时间，保留完整文件的过期日期和回收顺序。[open_blob()](runtime/blob_cache.py) 在命中缓存时通过根目录共享锁更新时间，避免清理覆盖并发读取的记录。

若还需要空间，[`admit_download()`](runtime/blob_cache.py) 按最近使用时间从早到晚锁定空闲文件，先估算能释放的空间。若预计无法满足本次预留，保留已有完整文件。若预计足够，每回收一个文件就重新检查，空间足够即停止。预留结束后释放清单锁，再把本次回收导致的失效链接改为 `.evicted-` 标记，保留原发布时间。链接处理失败时记录告警，留待定时巡检重试。空间或配额不足时，固件准备会记录告警并保留能挂载的文件，已通过资源检查的任务仍可启动。巡检会报告缺项。镜像服务仍返回 HTTP 507。

收到 HTTP 507 后，容器会重试本地镜像服务。[fill()](runtime/blob_cache.py) 将上次预留失败时的文件大小保留 45 秒。期间每次请求都先在本地检查容量，空间恢复后可以立即重试。超过 45 秒后，下一次请求会重新检查磁盘余量，并按上游返回的新长度预留空间，避免错误的 `Content-Length` 长期阻止下载。文件长度未知时仍按块预留。若文件系统在预分配或写入时才报告空间或配额不足，宿主机会尝试记录失败时间，等待 45 秒再重试。

### 复用 Rust 下载与编译结果

同一宿主机的 Agent 使用相同的本地 `TGOSKITS_CACHE_DIR` 即可默认共享 Cargo 下载。安装 sccache 后，下一次检查会自动使用它。无需在 Jenkins 添加两个开关，也无需新增 Pipeline、插件或重建镜像。只让可信任务使用这些可写目录。

| 功能 | 默认行为 | 需要关闭时设置 |
| --- | --- | --- |
| Cargo 下载 | 每台主机按工具链共享下载和包锁。每项任务保留独立的 `target/` | `TGOSKITS_CARGO_SHARED=false` |
| 编译缓存 | 检测到 `$TGOSKITS_CACHE_DIR/bin/sccache` 可执行时只读挂载到检查容器。常规 StarryOS QEMU 的完整套件和增量用例按架构复用，其他检查按执行器复用 | `TGOSKITS_SCCACHE=false` |

Cargo 下载共享无需额外安装工具。要复用编译结果，在 qcls1 和 qcls2 上分别以 Agent 用户 `tgci` 准备一次可执行文件。下面的 Bash 命令适用于 x86_64 Linux，固定 [sccache 0.22.0](https://github.com/mozilla/sccache/releases/tag/v0.22.0) 并核对压缩包摘要。示例路径应与 Jenkins 节点一致。

```bash
(
  set -eu
  cache=/srv/ci/cache/tgci
  mkdir -p "$cache/bin"
  tmp=$(mktemp -d "$cache/bin/.sccache.XXXXXXXX")
  trap 'rm -rf -- "$tmp"' EXIT
  cd "$tmp"
  name=sccache-v0.22.0-x86_64-unknown-linux-musl
  curl -fsSL --retry 2 "https://github.com/mozilla/sccache/releases/download/v0.22.0/$name.tar.gz" -o release.tar.gz
  echo '4b3f16ecc0fb2062961848ec79443fe1a925be80b9d1f9a6985a4fbd839e357c  release.tar.gz' | sha256sum -c -
  tar -xzf release.tar.gz "$name/sccache"
  chmod 755 "$name/sccache"
  mv -T "$name/sccache" "$cache/bin/sccache"
)
```

运行一次 `tgoskits-maintenance`，按[节点检查](#节点检查)核对两份 `host_check=true` 报告中的 `cargo_shared`、`sccache_enabled`、`sccache_version` 和 `sccache_kib`。默认未安装时，巡检报告 `sccache_enabled=false`，任务使用普通编译。若显式设置 `TGOSKITS_SCCACHE=true`，缺少可执行文件会触发巡检告警。

复测 StarryOS QEMU 时，在同一宿主机上对比相同架构的两次可信构建。即使 Jenkins 换了执行器或分配了带 `@2` 的工作区，同一检查也能复用编译缓存。首次构建或调度到另一台主机时可能没有命中。若看到 `sccache disabled` 或 `sccache startup failed`，该任务会使用普通编译。容量与清理规则见 [Rust 缓存](architecture.md#52-rust-缓存)。

常规 StarryOS QEMU 默认设置 `CARGO_PROFILE_DEV_DEBUG=0`，减少宿主工具的调试信息，保留调试断言和内核的 release 配置。容器中已有的显式设置优先。用 `metrics.json` 的 `axbuild_seconds` 区分内核构建、测例准备和 QEMU 运行时间。每个阶段按日志累加，未观测到的阶段不显示。`build` 与 Cargo 计时有重叠，不能直接相加。

每台宿主机的 Cargo 下载缓存默认预算为 20 GiB。可选变量 `TGOSKITS_CARGO_CACHE_GIB` 接受正整数，单位为 GiB。手动巡检只预览回收对象。定时巡检按最后使用时间优先回收最旧的空闲目录，必要时会回收整个工具链的下载缓存，下一次构建会重新下载。使用中的目录保留。`cargo_kib` 包含整个目录的实际占用，`cargo_limit_kib` 是受管缓存预算。手动预览后实际占用仍可能高于预算，是否超额以维护日志中的受管目录统计和预计回收量为准。

### 每台宿主机共享 Git 对象

同一台宿主机的 Agent 使用同一个用户和同一个本地缓存目录。需要命令行 Git、Bash、`flock` 和 `sha256sum`。当前 [Job DSL](../../jenkins/pipelines/jobs.groovy) 使用公开的 HTTPS 仓库。获取巡检文件和同步缓存时，命令行 Git 直接读取 SCM 的 URL。私有仓库需要为 Agent 配置非交互式读取权限。不要在 URL 中写入令牌，也不要跨仓库或信任边界共享缓存。

每台主机只保留一份 Git 缓存，路径为 `$TGOSKITS_CACHE_DIR/git/tgoskits.git`。如果主机运行过旧版流水线，先按[升级与故障恢复](architecture.md#54-升级与故障恢复)清理旧缓存。可手动执行一次 `tgoskits-maintenance` 预热两台主机，普通构建也会自动初始化。

主任务和常规子任务共享一次构建身份，手动单独运行的任务使用自己的构建号。只在实际分配任务的主机上同步。健康路径下，计划节点出现一次 `Git cache seeded from workspace`，另一台主机首次参与时出现一次 `Git cache fetched from SCM`，后续检出显示 `Git cache hit`。

以 Agent 用户进入正在运行的测试工作区，可以查看当前提交、对象来源和借用情况。

```bash
git rev-parse HEAD
cat .git/objects/info/alternates
git count-objects -vH
repo="${TGOSKITS_CACHE_DIR:-$HOME/.cache/tgoskits-jenkins}/git/tgoskits.git"
git --git-dir="$repo" for-each-ref --format='%(refname) %(objectname)' refs/jenkins
```

独立检出时可以没有 `alternates` 文件。若日志显示 `Retrying pinned SCM checkout` 或 `Git history validation failed`，当前任务会绕过缓存，按同一 SHA 重试。若计划节点在提取控制脚本时失败，日志会显示 `Git reference checkout or control snapshot failed`。流水线清空残留脚本，按已确认的源码和控制脚本提交独立检出并重试一次。可通过控制台和两份宿主机巡检报告确认恢复进度。

| 日志或报告 | 含义 |
| --- | --- |
| `REVISION_UNAVAILABLE` | 同步后仍找不到指定提交。检查是否发生强推或删分支，检出只重试原 SHA |
| `Git cache damaged` 或 `git_cache.state=degraded` | 完整性检查确认损坏，暂停新增借用 |
| `Git repair deferred` | 等待在用的工作区退出，或等待下次检出或巡检重试 |
| `Git cache restored` | 已验证并替换仓库，下一次巡检应显示 `git_cache.state=ready` |

当 `git_cache.unresolved` 大于零时，检查裸仓库的 `refs/jenkins/active/`，确认是否有未结束的 Git 操作、残留锁或损坏引用。健康探测只记录告警，状态显示 `blocked`。若同时存在修复请求，状态仍显示 `degraded`。维护任务持有仓库锁后若仍发现无法识别的目录项，会停止本次 Git 回收或替换并报错。脚本不会自动删除这些目录项。

自动修复无需打开定时任务。借用失败后，流水线用独立检出的源码执行 [`seed --verify-cache`](runtime/git_reference.py)，检查已有缓存中的对象内容。确认损坏且没有工作区借用时立即重建。重建期间需要额外容纳一份裸仓库的临时空间，成功后只保留一份。长期处于 `degraded` 时，先看 `git_cache.active`，再检查 Git 远端、磁盘空间和[恢复条件](architecture.md#54-升级与故障恢复)。

### 定时任务

定时巡检会回收异常退出后留下的工作区源码与编译产物。启用前先手动运行维护任务，检查日志里的 `Old workspace lease`，确认这些目录仅存放 CI 临时文件。超过 24 小时且通过[归属与挂载检查](architecture.md#5-缓存与清理)的工作区才会清理。遇到 `Invalid workspace lease` 或 `Workspace recovery deferred` 时，按节点和记录核实占用情况。

定时任务默认关闭。需要时设置 Jenkins 全局变量 `TGOSKITS_SCHEDULES=true`，再分别运行对应任务刷新计时配置。按北京时间，主任务每天 00:00 执行全量 CI，Starry Apps、AxVisor Nightly、Benchmarks 和维护任务分别在 02:00、03:20、05:40 和 10:00 启动。也可以使用 [部署脚本](deploy.py) 比对并刷新有差异的任务。

定时维护会删除空闲超过 14 天的 Cargo、sccache、Zephyr 和构建输入缓存目录，并检查 Cargo 下载和构建输入预算。Git 缓存空闲时释放超过 24 小时的构建记录，首次及距离上次成功回收超过 7 天时执行 Git GC。若 Git 锁被占用或工作区仍在借用缓存，负责维护的 Agent 每隔 30 分钟重试一次预热和回收，最多重试两次。等待期间释放执行器。该节点在 Git 尝试结束后再维护其他缓存并发布健康报告。关闭定时任务后，Git GC 和残留工作区巡检停止自动运行，磁盘压力触发的空闲缓存回收仍生效。定时执行使用 SCM 配置的分支，正式迁移时需确认分支，并避免和 GitHub 定时任务重复执行。

### Jenkins 测试清单

测试清单统一放在 `jenkins/checks/`，流水线和任务定义统一放在 `jenkins/pipelines/`。Jenkins 从检出的提交读取下列 TOML。原有 GitHub CI 单独运行，修改 Jenkins 清单不会改写 GitHub 的测试矩阵。手动构建和定时任务不需要 GitHub Actions 触发。

| 任务 | 清单 |
| --- | --- |
| Preflight | [common](../../jenkins/checks/common/) 中的格式、文档、静态检查及 Jenkins 回归 |
| Workspace | [workspace](../../jenkins/checks/workspace/) 中的 Cargo、组件和工具检查 |
| ArceOS | [QEMU](../../jenkins/checks/test-suit/arceos/qemu.toml)、[实板](../../jenkins/checks/test-suit/arceos/boards.toml) |
| StarryOS | [QEMU](../../jenkins/checks/test-suit/starryos/qemu.toml)、[实板](../../jenkins/checks/test-suit/starryos/boards.toml) |
| AxVisor | [QEMU](../../jenkins/checks/test-suit/axvisor/qemu.toml)、[实板](../../jenkins/checks/test-suit/axvisor/boards.toml)、[宿主机](../../jenkins/checks/test-suit/axvisor/host.toml) |
| 应用夜间测试 | [StarryOS](../../jenkins/checks/apps/starry/) 由 `tgoskits-starry-apps` 执行，[AxVisor](../../jenkins/checks/apps/axvisor/) 由 `tgoskits-axvisor-nightly` 执行 |
| 性能夜间测试 | [benchmarks](../../jenkins/checks/benchmarks/) 中的预构建、性能测试和配套检查 |

[计划生成器](pipeline/matrix.py) 的 `catalog()` 按相对路径排序并递归读取各目录内的 TOML。日常 CI 只读取 `common/`、`workspace/` 和 `test-suit/` 下相应的系统目录。应用和性能任务由 Jenkins 定时或手动触发，开启定时需要 `TGOSKITS_SCHEDULES=true`。手动指定 `APPS` 或 `ARCHES` 时，沿用 StarryOS 应用筛选，跳过无关宿主机回归。重跑迁移前的提交时使用原有清单和任务范围。

### 添加测例

在 `test-suit/`、`apps/` 和 `benchmarks/` 的系统子目录中按执行环境选择文件。需要模拟器的检查放入 `qemu.toml`，实体板放入 `boards.toml`，仅在构建容器中运行的检查放入 `host.toml`。复合命令按所需环境整体归类。例如 [AxVisor 定时器压力测试](../../jenkins/checks/apps/axvisor/qemu.toml) 和 [StarryOS 性能测试](../../jenkins/checks/benchmarks/starry/qemu.toml) 都使用 QEMU。NixOS 专用镜像检查单独放在 `apps/starry/nixos.toml`，性能测试的宿主机检查放在 `benchmarks/<系统>/host.toml`。每条 `[[check]]` 只需要填写 `command`。例如在 `jenkins/checks/test-suit/starryos/qemu.toml` 中添加一个 QEMU 用例时，可使用下面的格式，将占位符替换成实际用例名。

```toml
[[check]]
command = "cargo xtask starry test qemu --arch riscv64 --test-case <用例名>"
```

长期维护的检查建议显式填写 `id` 和 `name`。公共检查用简短的项目名，模拟器检查的 ID 用 `qemu` 标明环境，实板检查用 `board`，例如 `starry-board-sg2002`。ID 只使用小写字母、数字和连字符。标题以 `Board` 或 `QEMU` 开头，省略所属任务名，例如 [ArceOS CPU 检查](../../jenkins/checks/test-suit/arceos/qemu.toml) 使用 `arceos-qemu-cpu-x86-64` 和 `QEMU x86_64 · CPU`。手动填写 `CHECK_ID` 时使用待测提交中的 ID，历史构建的归档沿用当时的 ID。

文件位置决定所属任务和执行环境，板测清单自动选择板测节点。命令未指定 ID 时，计划生成器用目录、文件名、命令摘要生成稳定 ID，调整清单顺序不会改变它。相同清单中需要重复执行相同命令时请分别设置不同的 `id`。普通检查按命令退出码生成一项 JUnit 结果，常规板测按测试组记录。多行脚本使用 TOML 多行字符串。

需要 LVZ 专用镜像时指定 `image = "lvz"`。可选字段还包括 `name`、`timeout_minutes` 和 `incremental_command`。如需精确限定增量范围，可配置 `impact_targets`、`impact_packages`、`impact_paths` 和 `suite`。独立性能命令默认直接执行，需要复用预编译工具或解析性能指标时再设置 `phase` 或 `performance_report`。

[增量筛选](pipeline/changes.py) 只在 PR 和有基准提交的非主干分支推送时启动，复用仓库的包依赖分析和测试用例发现函数。[命令解析](pipeline/routing.py) 可识别单行 `cargo xtask <系统> test board` 和 `test qemu`，从静态参数和板卡构建配置提取板型、架构、用例或测试组。显式筛选配置优先。板测示例如下。

```toml
[[check]]
command = 'cargo xtask axvisor test board --board asus-nuc15crh --test-case linux --server "$OSTOOL_SERVER"'
```

板测命令支持直接调用 Cargo，也支持在前面加 `KEY=value` 或 `env KEY=value`。[命令解析器](pipeline/cargo_command.py)也能识别 `cargo +nightly --quiet xtask` 等带工具链或全局参数的命令。板型须写成明确的名称，便于维护任务提前核对。主 CI 的每个板测检查只执行一次 `cargo xtask … test board`，确保一份事件日志对应一次测试。可以在同一检查中先拉取镜像。StarryOS 和 ArceOS 每次指定一个板型，多个板型分开写成多个 `[[check]]`。AxVisor 支持在一次命令中用逗号分隔多个板型。

日常增量计划会跳过仅供夜间任务使用的应用和性能套件，仍按路径运行 `ci-config`、qperf 等相关检查。日常测试依赖的应用输入（例如 `apps/starry/ivshmem`）仍会触发对应的系统测试。三个夜间任务始终选择全部已启用的检查。

仅修改 ASUS 的板测配置时，计划只选中这条命令。修改 Jenkins 清单本身会触发整个主任务。涉及多个系统时合并各自的筛选结果。系统已知但测例无法匹配时扩大到该系统，变更范围未知或依赖分析失败时执行完整主任务。动态命令和跨系统依赖可能无法准确推导，建议显式声明其范围并启用每日全量回归。

按套件选择用例时，只有能够完整解析且与 `suite` 一致的单条 QEMU 命令才会缩小到具体用例。板测、复合脚本和含额外参数的命令按原检查执行一次。例如改动 StarryOS AArch64 的共享构建配置会同时运行普通 QEMU 测试和内核测试，改动 ArceOS RISC-V 的 `task-ipi` 配置也会保留绑定宿主 CPU 的专项测试。

[增量筛选](pipeline/changes.py) 会保留当前计划内 `impact_paths` 直接命中的检查。它不会跨目录把夜间检查加入主 CI。[Workspace](../../jenkins/checks/workspace/tools.toml) 保留 qperf 宿主机回归。[linux-perf 下载恢复检查](../../jenkins/checks/apps/starry/host.toml) 仅随 Starry Apps 定时运行，手动开启 `RUN_CLIPPY_ALL` 只额外选择完整 Clippy。

对 `suite` 中登记的 `ktest-qemu` 和 `ktest-board`，只要声明的软件包受影响，或变更位于声明的配置目录内，计划就会保留该检查的完整命令。例如修改 `axvm-kernel-tests` 的 `loongarch_iocsr.rs`，计划会选中 [AxVisor 清单](../../jenkins/checks/test-suit/axvisor/qemu.toml)里的 `axvisor-qemu-loongarch64`，沿用 LVZ 镜像。

Agent 缺少 Cargo 时，[计划脚本](pipeline/plan.py) 在本机缓存的标准容器中读取 Cargo 元数据。节点需能检出基准提交。

### 板型与运行环境

当前主任务在 [StarryOS](../../jenkins/checks/test-suit/starryos/boards.toml) 上测试 SG2002、VisionFive2 和 BananaPi K3，在 [AxVisor](../../jenkins/checks/test-suit/axvisor/boards.toml) 上测试 ASUS 的 Linux 客户机。飞腾派和天虹 MiniPC D3 已暂停。[节点巡检](runtime/health.py) 从启用的检查推导所需板型。

常规系统板测放在 `boards.toml` 中。计划阶段会核对板测标记和命令，写在普通 QEMU 清单里的板测命令会报错。为每条板测命令显式填写 `--server "$OSTOOL_SERVER"`。Docker 传入 Jenkins 全局变量，由容器内的 Shell 展开。增量计划按板测条目执行，多个变更命中同一条目时只运行一次。现有清单保留固定 ID 和可选的手动快捷选项 `scope`。新测例可以通过子任务的 `CHECK_ID` 单独运行，无需增加菜单选项。未接入的板型保留为注释。

[K3 启动检查](../../test-suit/starryos/board/bananapi-k3/boot/board-bananapi-k3.toml)通过 OSTool Server 获取该板卡绑定的设备树。Jenkins 在同一个工作区先执行 `cargo xtask image pull` 准备通用 RISC-V BusyBox 镜像，再执行板测。镜像准备失败时不会申请板卡。宿主机无需分发设备树和根文件系统。旧版任务全部结束前，保留原有的板测文件供旧版使用。详见 [K3 启动说明](../../.agents/skills/arch-platform-porting/references/boot-debugging.md#starryos-原生启动)。

ArceOS、StarryOS 和 AxVisor 的常规板测每条 `[[check]]` 运行一次 `cargo xtask … test board`，一次可以包含多个测试组。子任务在 `target/jenkins/checks/<检查 ID>/` 归档 `events.jsonl`、`report.xml` 和 `test.log`。[报告脚本](runtime/junit.py)要求命令成功、事件完整、至少一组通过且没有失败组。事件中的板型必须与命令指定的板型一致。StarryOS 显式选择测例时，报告还会核对测例集合。部分组因缺少环境变量跳过时，JUnit 保留跳过标记。全部跳过时该检查失败，即使命令返回 0。JUnit 保留每组的跳过记录，另记一条执行失败。

单组板测失败时，如果日志末尾有内核记录的同步致命信号，JUnit 和构建摘要会标明 `SIGILL`、`SIGSEGV`、`SIGBUS` 或 `SIGFPE`。多组共用一份日志时只报告各组的事件结果，避免把其他组的信号记在失败组上。

[执行脚本](pipeline/run_check.py)通过 [Docker 入口](runtime/docker_run.py)运行矩阵任务，测试容器统一映射 `/dev/kvm`。计划、检查、结果汇总和维护入口都限定在节点清单内的八个 Linux Agent。新增节点时同步更新 [节点清单](pipeline/layout.py) 以及两份 Groovy 入口的 `agentPool`，部署一致性测试会检查它们。已有 `kvm` 标签可以保留。所有候选节点都需要允许 Docker 映射该设备，否则普通任务也可能启动失败。VMX 测例还要求支持嵌套虚拟化。[ArceOS 组件加载器和模块检查](../../jenkins/checks/benchmarks/arceos/host.toml)在 Benchmark 的 ArceOS 分支并行执行，不依赖 StarryOS，也不生成性能报告。任一检查失败会使 Benchmark 失败，其他分支继续运行。

[AxVisor 任务切换交叉测试](../../jenkins/checks/benchmarks/axvisor/host.toml)和 [StarryOS 块设备板测封装检查](../../jenkins/checks/benchmarks/starry/host.toml)独立执行。只有 StarryOS 性能测例需要 tg-xtask 时，Jenkins 才构建一次并分发到各个工作区。这些测例只等待 Build xtask 成功。当前未启用依赖 OrangePi 的性能测例。

[StarryOS 性能清单](../../jenkins/checks/benchmarks/starry/qemu.toml)用 `performance_report` 指定预期指标。例如 `performance_report = "block-io"` 要求日志至少能解析出一项 `block-io/` 指标。只有其他测例的指标时，检查会失败且不生成性能报告。旧清单中的布尔值 `true` 仍使用通用解析。

[StarryOS 应用清单](../../jenkins/checks/apps/starry/nixos.toml)中的 `nixos-qemu-x86-64` 使用专用配置 `image = "nix"`，`command` 只写容器内的命令。[launch_nix()](runtime/docker_run.py) 将工作区挂载到 `/workspace`，沿用 Nix 镜像的工具链，取消时与普通测试共用 [managed_run()](runtime/docker_run.py)。该测例只允许受信任的 StarryOS 应用任务执行。每台宿主机应在 Jenkins 使用的 Docker 上下文中提前执行 `docker pull docker.io/nixos/nix:2.33.1`。缺少镜像时巡检会告警，测例启动会失败。单独运行时在 `tgoskits-starry-apps` 中填写 `APPS=nixos`，架构留空或指定 `x86_64`。

手动填写 `APPS` 时使用相对于 `apps/starry/` 的应用根目录。Jenkins 遇到应用根目录就停止向下查找，例如可以填写 `linux-perf`，填写 `linux-perf/rust` 会在生成计划时被拒绝。通用模板不声明额外运行能力。应用的 `requires` 列出能力时，计划会提示缺少的能力，例如 `venus-regression` 需要 `virgl`。NixOS 仍由带 `--cap nix` 的专用模板执行。

重跑旧提交时，[legacy_nix_payload()](pipeline/matrix.py) 识别旧版清单中固定的 `docker run` 格式，只提取 `sh -lc` 内的测试脚本，仍由 Jenkins 统一启动和回收容器。选中 NixOS 测例且无法识别旧格式时，计划会报错，避免直接在宿主机执行清单命令。未选中 NixOS 的任务不受这项检查影响。

## 在 Jenkins 中统一配置板测服务

在 Jenkins 的 **Manage Jenkins → System → Global properties** 中勾选 **Environment variables**，添加下表中的变量并保存。非默认端口直接写进 URL。示例域名需替换为实际地址。

| 名称 | 示例值 | 用途 |
|---|---|---|
| `OSTOOL_SERVER` | `https://board.example.invalid:8081` | 必填，认证模式要求 HTTPS |

节点或任务中的同名变量可能覆盖全局值。全局变量仅填写地址，不要填入令牌。[执行脚本](pipeline/run_check.py) 检查变量并对日志中的服务地址脱敏。请限制节点、进程参数和日志的访问权限。

### 手动运行

进入 Common 下的 `tgoskits-ci`，选择 Build with Parameters。保留 `CI_EVENT=workflow_dispatch`，用 `TEST_SCOPE` 选择范围。留空 `EXPECTED_SHA` 时使用 SCM 分支，指定时填写完整提交哈希。GitHub Actions 的 `scope` 使用相同选项，所有请求都发送给主任务。

| 范围 | 内容 |
| --- | --- |
| `ci` | 执行 CI 计划选中的检查 |
| `cargo` | 静态检查和工作区中的 Cargo 命令 |
| `qemu` | 三个系统的 Cargo xtask QEMU 测试 |
| `qemu-standard` | 使用标准镜像的 QEMU 检查，包含 KVM 测例，排除 LVZ |
| `sg2002`、`visionfive2` | StarryOS 启动测试 |

手动 Cargo 和 QEMU 选测按清单中直接调用的 `cargo` 命令识别，支持缩进、反斜杠续行和 `&&` 等命令分隔符。QEMU 识别 `cargo xtask <系统> test qemu` 和 `cargo xtask ktest qemu`。选中后仍执行整条检查脚本。解析时不展开变量、别名或外部包装脚本。

单独构建系统任务时，保留 `TEST_SCOPE=ci`，按需填写 `CHECK_ID`。例如在 StarryOS 中填 `starry-board-k3`。使用以下命令列出可选检查或验证筛选结果。

```sh
python3 scripts/jenkins/pipeline/matrix.py main
TEST_SCOPE=sg2002 python3 scripts/jenkins/pipeline/matrix.py main
```

### 按原计划重跑一项检查

增量检查的 `suite-...` ID 由原构建生成。要单独重跑，在对应的 Jenkins 子任务中打开 **Build with Parameters**，填写以下两项，其他参数保留默认值。

| 参数 | 填写内容 |
|---|---|
| `PARENT_BUILD` | 原 `tgoskits-ci` 主构建编号，勿填子任务编号 |
| `CHECK_ID` | 原计划中该阶段的完整检查 ID，例如 `suite-starry-qemu-aarch64-qemu-pid1` |

重跑时留空 `EXPECTED_SHA` 即可。流水线先读取原主构建的 `target/jenkins/report/matrix.json`，核对主构建编号、阶段和检查 ID，再按归档中的 `identity.PLAN_SHA` 检出源码。如果填写了 `EXPECTED_SHA`，它必须与归档中的 40 位提交哈希一致，否则在检出前停止。

流水线从原主构建恢复控制脚本、计划和触发类型。原 PR 仍使用隔离缓存。只执行指定检查，不补跑关联检查，不修改原构建的结果。归档过期、提交不符或当前阶段找不到该 ID 时，重跑失败。若需要按当前清单运行完整架构套件，留空 `PARENT_BUILD` 并使用固定 ID，例如 `starry-qemu-aarch64`。

## GitHub Actions 与 Jenkins

GitHub Actions 接入需要同时发布 `.github/workflows/jenkins.yml` 和 `.github/workflows/reusable-jenkins-checks.yml`。仅发布 [Jenkins 桥接脚本](github_bridge.py) 不会自动触发 Jenkins。启用工作流后，向 rcore-os/tgoskits 的 `jenkins-test` 分支推送或从同仓库向它提交 PR 时，Actions 调用主任务，由 Jenkins 的清单决定检查范围，包括选中的板测。

试运行期间，原 GitHub CI 保留 Plan CI 和 CI Configuration。在上述 push 和同仓库 PR 中，原矩阵跳过 [Jenkins 已覆盖的模板](../test/ci_plan.py)，继续执行 AMD SVM 和未迁移的板测。新增模板默认留在 GitHub。外部 PR、Dependabot PR、其他分支和手动运行沿用原有选择规则。两个工作流独立判断结果，Jenkins 失败时不会自动回退到原矩阵。要恢复原矩阵，移除 `.github/workflows/ci.yml` 规划步骤中的 `JENKINS_CI_BRANCH` 设置。

同一提交关联 PR 时优先检查整个 PR。例如 `jenkins-test` 已向 `dev` 提交 PR，先推送驱动改动，再推送文档改动。即使第一次构建被取消，第二次也会按 PR 的累计差异选择检查，覆盖仍保留的驱动改动。向 `jenkins-test` 提交的 PR 则直接使用 PR 事件。两种情况下每个事件都只提交一次 Jenkins 构建。

### 连接配置

GitHub 自托管 runner 需要 self-hosted、linux、board 标签、Python 3 和访问 Jenkins 的网络。GitHub 仓库密钥 `JENKINS_JOB_URL` 填完整任务地址，例如 `https://jenkins.example.org/job/TGOSKits/job/Common/job/tgoskits-ci/`。使用 HTTPS 传输凭据。仓库密钥 `JENKINS_USER` 和 `JENKINS_API_TOKEN` 使用可读取队列、查看任务、触发和取消该构建的服务账号。

默认情况下，Summary、Plan、各项日志任务和受信任事件的 Gate 使用现有的 `self-hosted`、`linux`、`board` 标签。桥接任务因来源限制而跳过时，Gate 仍在 GitHub 托管节点上处理失败结果。

如需把日志任务从板测运行器分离，先在可访问 Jenkins 的内网主机准备独立 GitHub Runner，添加 `self-hosted`、`linux`、`jenkins-observer` 标签。确认运行器在线，且包含 Python 3 和 Git，再在仓库 Settings → Secrets and variables → Actions → Variables 中建立 `JENKINS_OBSERVER_ENABLED`，值为 `true`。该开关对整个 Jenkins 工作流生效。尚无匹配节点时，开启会导致排队。清除该变量并重新触发即可恢复原节点池。

每个正在跟踪的检查占一个 Runner，Summary 也持续占一个。Plan 在检查开始前结束。可按同一时刻需要实时展示的检查数加上 Summary 估算槽位，另计并发工作流。增加 Jenkins Executor 不会缩短 GitHub 的分配等待时间。

推送事件使用工作流自带的 `GITHUB_TOKEN` 和 `pull-requests: read` 权限查询打开的 PR，无需新增密钥。[桥接脚本](github_bridge.py) 核对源仓库、分支和完整提交 SHA。匹配唯一 PR 时，运行摘要显示 PR 编号，Jenkins 参数为 `CI_EVENT=pull_request`，`SINCE_REF` 使用目标分支提交。没有打开的 PR 时按普通推送处理。若源分支已有 PR 但 SHA 不一致，等待 1 秒后再查一次。仍无法核对、匹配多个目标或查询失败时只运行一次全量主 CI。

Jenkins 的 Pipeline script from SCM 指向 jenkins-test。Git 配置应抓取同仓库各源分支，确保 PR 头提交可用。PR 使用目标分支上的 [触发脚本](github_bridge.py)，传入 PR 头提交的 EXPECTED_SHA。推送和手动运行传入触发提交。流水线在计划节点和每个执行节点按 SHA 检出并核对版本。[主流水线](../../jenkins/pipelines/pipeline.groovy)从 Jenkins 配置分支提取控制脚本，放在工作区外并只读挂载。PR 的测试清单、源码和测试命令来自待测提交。PR 的计划分析、编译和测试在容器中执行，使用本次工作区私有的 Cargo 下载目录，禁用共享 sccache 和 Wi-Fi 凭据透传。PR 仍可使用所选板测服务、网络和 KVM，只允许可信同仓库来源，配置分支需要保护。外部 fork 不接入此执行环境。

### 查看实时日志

[主工作流](../../.github/workflows/jenkins.yml) 按阶段调用[可复用工作流](../../.github/workflows/reusable-jenkins-checks.yml)。在 GitHub Actions 的 Jenkins CI 页面，Preflight 全选时包含 5 个独立任务。点开 `Preflight / Safe code ratio`，展开 `Follow Jenkins test output` 即可查看该项的日志。每个任务按检查 ID 筛选日志和核对 JUnit，单项日志省略重复的 ID 前缀。旧计划缺少名称或名称不符合公开规则时，任务标题使用检查 ID。任务摘要保留最近 80 行可公开的输出。完整日志可在内网 Jenkins 的对应构建中查看。

Summary 负责提交、取消和核对结果。Plan 读取同一请求的测试计划，按阶段生成矩阵。计划生成失败时，所有检查任务均跳过。选中 Preflight 时，其全部检查通过后才启动下游日志任务。只重跑读取任务会复用最近一次运行 Summary 的 Jenkins 构建。重新执行全部测试请选择 Re-run all jobs。

每个检查任务约每 5 秒读取一次日志，只输出该检查可公开的内容。实时日志包含 Clippy 包进度、QEMU 用例结果、阶段耗时和板卡启动进度。控制台仍在跟踪且约一分钟没有可公开的新行时，任务会提示仍在等待输出。这个提示只表示日志读取仍在继续。每个运行中的任务占用一个自托管 Runner 执行槽。容量不足时任务会排队。启动时如果子构建已经结束或已经有 JUnit 结果，跟踪器会优先读取本项归档的 `test.log`。没有可用归档时，正在运行的构建优先通过 Pipeline REST API 定位独立的 Shell 步骤。日志出现 `Following check FlowNode.` 表示已选中节点。节点尚未出现时最多查找 13 次，间隔约 5 秒。接口不可用、节点不唯一或读取失败时自动回退到共享控制台。已结束的构建缺少归档时直接补读共享控制台。日志请求支持 gzip，服务端未压缩时仍可读取。等待主构建超过 15 分钟仍未匹配到请求时，读取任务失败。控制台读取连续失败四次时，任务停止转发日志，直接核对 Jenkins 和 JUnit。

[日志跟踪器](github_logs.py)约每 15 秒查询一次 JUnit。[Jenkins 检查分支](../../jenkins/pipelines/common/report.groovy)在命令结束后一次发布该检查的所有测试组。已发布的检查补读一次控制台、复核构建身份后即可独立结束并释放 Runner。即使 Runner 在阶段结束后才启动，也按同一规则判定。至少一组实际执行且没有失败组时通过。报告缺失、计数矛盾或出现计划外检查时，跟踪器等待最终报告，仍无法核实则失败。

日志按行读取，跨页的行拼接后再过滤。每次响应先缓存过滤后的公开日志，超过 1 MiB 时转存临时文件，收到完整响应后按顺序输出。若已归档 `metrics.json`，单项摘要还会展示可用的 Jenkins 排队、检出和命令耗时，以及 CPU 时间、峰值内存、编译缓存命中率和 Cargo 并发数。StarryOS 还会列出构建、准备和 QEMU 各阶段的耗时，嵌套阶段不可直接相加。摘要单独保留最近 80 行。单用例报告记录命令耗时，多组板测只记录整项耗时。GitHub 优先展示 Jenkins 提供的套件耗时，缺少有效耗时时省略。

单项结果只反映该检查的测试结果。后续归档、清理或其他检查失败不会改写已结束的 GitHub Job。Summary 仍核对 Jenkins 最终状态和完整报告，合并门禁要求 Summary 和选中的检查都通过。

### 合并检查和取消

`Jenkins gate (system CI)` 核对推送和 PR 的 Summary、Plan 和各测试任务。已选任务须成功，未选任务须跳过，单独手动运行不产生该检查。外部 fork 和 Dependabot PR 会跳过内网任务，汇总检查会失败。试运行验证后可在 jenkins-test 分支保护中选择该检查，工作流本身不会修改仓库规则。

每次提交 Jenkins 时都会生成独立的 `REQUEST_ID`。桥接账号需要能读取队列项和当前任务的构建参数。若提交响应丢失，[`recover_submission()`](github_bridge.py) 最多查询三轮队列和该任务最近 30 个构建，使用请求编号、提交和测试参数定位唯一请求。每轮未找到时相隔 0.5 秒再查，即使此时收到取消信号，也保留剩余查询机会。已取消的请求一旦找到，就按队列或构建状态撤销原任务。脚本不会再次提交构建。找不到或匹配多个请求时，按 GitHub 摘要中的 `REQUEST_ID` 到 Jenkins 核对，确认没有在途任务后再手动重跑。

若已取得队列 ID，但查询该队列项返回 HTTP 404，或短暂故障经重试仍未恢复，脚本会按相同的次数和间隔查询该任务最近 30 个构建。若在查询期间收到取消信号且尚未找到构建，脚本会从队列列表核对原队列 ID、任务和全部提交参数。只有唯一匹配时才撤销排队。脚本最多发送一次撤销排队请求，再核对是否已启动构建。

恢复查询时，队列列表和构建列表独立读取。一方临时不可用或返回损坏的 JSON 时，脚本仍会从另一方查找原请求。若最终显示 `unconfirmed`，需要在 Jenkins 核对任务状态。

GitHub 运行摘要会给出 Jenkins 构建号、最终结果和可用的 JUnit 统计。只有构建为 SUCCESS、JUnit 统计有效、至少执行一项且没有失败时才通过。构建摘要缺少总数时，脚本读取同一次构建的 testReport，将通过数、失败数和跳过数相加得到总数。

从旧版升级时，将 `JENKINS_JOB_URL` 从 Variables 迁移到同名 Actions Secret，避免步骤环境输出暴露内网地址。运行期间可展开 `Run Jenkins and wait for the test result` 步骤查看进度。桥接脚本约每分钟查询各子任务最近 10 次构建，按请求 ID 和父构建号筛选。只有 Jenkins 已发布的 JUnit 计数才会显示。进度查询失败不影响最终报告核对。

GitHub 摘要中的 `Pipeline JUnit` 按子流水线计数。`Checks and board groups` 单独汇总普通检查和板测组的通过、失败、跳过数量。桥接账号需要能读取主构建归档的 `jenkins-children.json` 和对应子构建的 JUnit。桥接脚本用主任务的 `selected-checks.json`、子任务清单、主任务 JUnit 数量和子任务的 JUnit 检查 ID 逐层核对。缺失制品、读取失败或检查清单不一致时，保留已有明细并阻止 GitHub 门禁通过。部署时需同时更新 Jenkins 和桥接脚本。GitHub 仅显示构建号、检查名和脱敏后的失败原因。内网日志链接仅在本地命令行显示。摘要中的 `REQUEST_ID` 可用于核对 Jenkins 构建参数。

Preflight 失败时，[主任务](../../jenkins/pipelines/common/controller.groovy)会列出被拦截的流水线。如果主任务只记录了一项失败，且唯一执行的子任务是 Preflight，[结果汇总](github_bridge.py)会列出未启动的下游任务。即使 Preflight 没有生成 JUnit，也会保留其构建号并标明报告不可用。对能够识别的 JUnit 失败消息，摘要会展示退出码、中断或超时、板测组失败或报告无效等信息，不复制原始日志内容。

同一 PR 更新、同一分支再次推送，或手动取消 GitHub Actions 时，运行器会向当前步骤发送[取消信号](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-cancellation)。工作流使用 `exec python3`，让桥接脚本直接接收 SIGINT 和 SIGTERM。

- 如果任务仍在排队，脚本请求撤销该队列项并回读状态。若 Jenkins 刚好分配了构建号，继续核对对应构建。
- 如果任务正在运行，脚本核对队列 ID、REQUEST_ID、提交和测试参数后，向该构建发送 [stop 请求](https://www.jenkins.io/doc/book/using/aborting-a-build/)。脚本短暂等待结束状态。看到 `ABORTED` 才能确认 Jenkins 已中止。若输出 `unconfirmed`，按日志中的编号检查队列或构建。
- 板测脚本收到终止信号时，按 Docker 写入的容器 ID 停止当前临时容器，随后由流水线归档并清理临时文件。脚本不会停止常驻容器或其他任务的容器。
- 短暂断线或服务暂时不可用时，状态查询会有限重试。取消时查询仍失败，已核对过身份的运行中构建会收到一次停止请求。若停止响应丢失，脚本只回读原队列项或构建，避免重复停止。运行器离线、进程被强制终止或 Jenkins 持续不可达时，需人工核对构建和 OSTool 租约。

可用 `python3 scripts/jenkins/tests/test_github_bridge.py -v` 在本机模拟 Jenkins，检查参数、结果和中断处理，无需真实凭据。

### 离线复查 SG2002 启动结果

本地试跑客户端在工作区保存最新结果 `target/jenkins/sg2002-result.json` 和分构建记录 `sg2002-result-<构建号>.json`。以下命令只读取本地文件，无需 Jenkins 凭据，也不会触发构建或占用开发板。

```sh
python3 scripts/jenkins/board_result.py target/jenkins/sg2002-result.json
```

[复查脚本](board_result.py) 要求 Jenkins 状态为 `SUCCESS`，JUnit 失败数和跳过数均为零，且只有一条已通过的 `boot/licheerv-nano-sg2002` 结束事件。旧记录同时缺少总数和通过数时，脚本使用已核对的事件数量。显式零值、计数冲突、缺失报告和其他板型的事件均会使复查失败。
