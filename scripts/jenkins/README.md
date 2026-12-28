# TGOSKits Jenkins CI 首次接入

部署架构、临时工作区、任务取消、清理策略和上线步骤见[持续集成与实体板测试方案](architecture.md)。

推送和同仓 PR 由[仓库 Webhook](github/webhook.md)直接触发 Jenkins。日常派发不使用 GitHub Runner。Jenkins 以 GitHub App 身份回写提交的 Checks，整轮结果见 **Jenkins / CI**。

## 共用日常任务

两个分支共用同一组 Web 任务。完整接入分支负责系统巡检、定时和日常任务。自动派发根据控制提交中的 [events.toml](github/events.toml) 选用完整或混合模式。混合模式按 `.github/ci/jenkins.toml` 筛选日常检查，其余检查留在 GitHub。Jenkins 独立构建和 AtomGit 轮询继续使用完整目录。混合清单的每个 ID 对应一个结果，缺少清单或出现未知、重复、阶段不匹配的 ID 时构建失败。

混合接入分支只需在共用任务尚未升级时运行 `python3 scripts/jenkins/deploy-shared.py --apply`，通过 `JENKINS_URL` 指定控制器或通过 `JENKINS_SSH_HOST` 指定 SSH 目标。部署前按 Web 的实际定时设置配置 `TGOSKITS_SCHEDULES`。不带参数只检查配置。发布后不必为另一个分支重复部署。部署工具只识别本分支历史中的启动脚本及合并提交前已发布的指定版本，手工修改过的脚本需单独核对。

## 任务布局

`scripts/jenkins/` 集中管理持续集成。测例放在 `checks/`，Groovy 流水线放在 `pipelines/`，Python 选测与执行入口放在 `planning/`。容器和资源调度由 `runtime/` 负责，缓存、报告和 GitHub 桥接分别放在 `cache/`、`reports/`、`github/`。本地回归测试位于 `tests/`。

### 部署分支

`main`、`dev`、`jenkins-test` 和以它们为目标的同仓 PR 可使用完整模式。推送读取该提交的策略，同仓 PR 读取目标提交的策略。外部 PR 和 Dependabot 在 [GitHub 托管环境](../../.github/workflows/jenkins-external-pr.yml)执行。无需配置 Actions 变量 `TGOSKITS_BRANCH`。

| 触发方式 | 流水线脚本 | 待测源码及清单 |
|---|---|---|
| GitHub 推送、手动运行 | 事件提交 | 事件提交 |
| 同仓 PR | 事件中的目标提交 | PR 头提交 |
| Jenkins 手动运行 | 启动时解析 `CI_REF` 的最新提交 | 同一提交 |
| AtomGit | 轮询发现的提交 | 同一提交 |
| 子任务和单项重跑 | 父构建快照 | 父构建的待测提交 |

手动构建可在 `CI_REF` 填分支名或 `refs/heads/<分支名>`，留空时使用远端默认分支。选择 AtomGit 时必须填写分支。只允许受信任的操作员选择脚本来源。脚本提交须包含可运行的 Jenkins 框架。`SINCE_REF` 仅用于增量比较。

部署命令默认取本地检出的分支，`TGOSKITS_BRANCH` 可显式选择系统任务的 SCM 分支。午夜定时主任务和夜间任务优先使用 Jenkins 全局变量 `TGOSKITS_BRANCH`，未设置时跟随远端默认分支。手动主任务仍按 `CI_REF` 选择，留空使用远端默认分支。若默认分支还没有框架，请在 Jenkins 全局环境设置 `TGOSKITS_BRANCH` 指向已部署的分支后再启用定时任务。终端中的变量不会自动传入 Jenkins。

首次接入 `dev` 分两次合入。先合入控制脚本、清单及其依赖，保留原 CI。确认目标分支已有可用脚本并完成 Jenkins 部署，再通过第二个 PR 启用新工作流和门禁、移除重复检查。PR 从目标提交读取控制脚本，提前配置触发分支无法补齐文件。

切换系统任务分支时按以下顺序操作。

1. 暂停自动触发，等待队列和构建排空。确认 GitHub 的 `dev` 已包含新脚本。使用 AtomGit 时也要等镜像同步完成。
2. 在部署终端运行 `export TGOSKITS_BRANCH=dev`。使用 Job DSL 时给种子任务传入同名参数。
3. 更新系统任务的 SCM 脚本路径及分支。使用 Job DSL 管理的实例可从目标提交运行[种子任务](pipelines/jobs.groovy)。部署脚本发现任务定义不匹配时会停止，请先核对自定义任务。
4. 运行 `python3 scripts/jenkins/deploy.py --check` 核对配置，再用 `--deploy` 注册参数并完成巡检。使用 AtomGit 时，随后加上 `--atomgit` 分别检查和部署。按实际配置传入 `--schedules on` 或 `--schedules off`。
5. 恢复触发并核对控制脚本和待测代码各自的提交号。切换后请新建构建，缺少当前脚本归档的历史构建无法单项重跑。

### Jenkins 任务

| TGOSKits 下的文件夹 | 任务名称 | 用途 |
| --- | --- | --- |
| Common | `tgoskits-ci`、`tgoskits-preflight`、`tgoskits-workspace` | 编排、静态门禁、工作区检查 |
| ArceOS | `tgoskits-arceos` | ArceOS |
| StarryOS | `tgoskits-starryos`、`tgoskits-starry-apps` | 系统检查和独立应用测试 |
| AxVisor | `tgoskits-axvisor`、`tgoskits-axvisor-nightly` | 系统检查和独立夜间回归 |
| Performance | `tgoskits-benchmarks` | 性能矩阵和报告 |
| System | `tgoskits-maintenance` | 检查磁盘，更新标准和 LVZ 镜像，定时维护 Git 和 Cargo 缓存 |
| System | `tgoskits-atomgit-poll`、`tgoskits-atomgit-dispatch` | 轮询 AtomGit 分支，派发并跟踪共享主任务 |

六个日常任务和三个夜间任务共用 Jenkins 沙箱内的 [bootstrap.groovy](pipelines/bootstrap.groovy)。建议使用部署脚本安装。使用 Job DSL 时，种子任务工作区须包含这份文件。手动创建时选 Pipeline script、开启 Groovy Sandbox，粘贴该文件内容。主任务和独立启动的子任务根据 `CI_SOURCE` 从对应仓库按本次选定的提交加载 [pipeline.groovy](pipelines/pipeline.groovy)。默认选择 GitHub。主任务归档 `ci-source`、`ci-branch` 和受信任的脚本，子任务与单项重跑沿用同一份归档。缺少来源标记或流水线脚本时，子任务直接失败。

其他任务继续使用 Pipeline script from SCM。维护任务使用 [system/maintenance.groovy](pipelines/system/maintenance.groovy)，轮询和派发使用 AtomGit 的 [system/atomgit.groovy](pipelines/system/atomgit.groovy)。分支使用 `*/<部署分支>`，保留分支名中的斜杠。先注册子任务，再注册主任务，最后启用轮询。首次无参数执行只注册参数并标记 `NOT_BUILT`。手动运行维护任务会检查磁盘、预热并尝试修复 Git 参考仓库，跳过定时回收。

主任务固定提交后，按 [Jenkins 测试计划](planning/matrix.py)选择任务组。需要 Preflight 时必须成功才会继续。Workspace、ArceOS、StarryOS 和 AxVisor 随后并行。父任务的 JUnit 每项对应一个子任务，详细结果保存在子任务。手动运行子任务时留空 `PARENT_BUILD`，可用 `CHECK_ID` 精确筛选一项。Starry Apps 支持 `APPS`、`ARCHES` 和 `RUN_CLIPPY_ALL`。

当计划包含 `sync-lint` 时，Preflight 会保留执行该检查时编译的 `tg-xtask`。下游容器打印 `Using tg-xtask from Preflight` 表示已使用同一次主构建的工具。独立启动子任务、计划跳过 Sync lint 或镜像无法启动该工具时，检查仍可通过原有 `cargo xtask` 命令运行。无需新增全局变量或单独的准备任务。

日常检查可在 TOML 中设置 `start_early = true`。计划生成器在增量选测之后，将标记的检查放在所属流水线的并行提交列表前面，同组保留原有顺序。Workspace 同时选中 `std-tests` 和 Clippy 时，先提交这两项。实际启动时间由 Jenkins 分配执行器决定。该设置不预留执行器，也不影响 Preflight 门禁、夜间计划和归档重放。

StarryOS 每个架构的系统套件和内核测试分别调度。例如，`starry-qemu-riscv64` 运行系统套件，`starry-ktest-riscv64` 运行内核测试。增量计划选中系统套件的单个用例时，`also_run` 会把相同架构的内核测试纳入计划。同一次计划内只添加一次。[x86_64 内核检查](checks/test-suit/starryos/qemu.toml)在同一任务中先运行默认配置，再启用 `virt` 运行一次，覆盖两种内存管理路径。手动指定 `CHECK_ID` 仍只运行指定检查。

日常 CI 按 Preflight、Workspace、ArceOS、StarryOS、AxVisor 分组。一项检查失败时，Jenkins 会取消[同组](pipelines/pipeline.groovy)排队和运行中的其他检查，保留已完成的结果。已进入测试命令且因同组失败被中断的检查在 JUnit 中记为跳过。尚未进入执行阶段的检查可能没有报告。GitHub 从 Checks 汇总各组结果。

Preflight 失败会阻止下游启动。其他组之间相互独立，例如 AxVisor 失败时 StarryOS 继续运行，整轮 CI 仍判失败。夜间专项和基准测试保留原有并行策略。

[Preflight 清单](checks/common/regression.toml)中的 `jenkins-tests` 在全量主 CI 和涉及 `scripts/jenkins/`、`.github/workflows/jenkins-ci.yml`、ArceOS 启动或驱动套件、AxVisor RISC-V QEMU 套件的变更中运行。手动验证时，在 `tgoskits-preflight` 选择 `TEST_SCOPE=ci`、填写 `CHECK_ID=jenkins-tests`。本地等价命令为 `python3 -m unittest discover -s scripts/jenkins/tests -v`，使用临时仓库和本机模拟接口，无需 Jenkins 凭据或开发板。

同一份清单中的 `ci-config` 在全量主 CI 和相关路径改动时运行。它执行 [CI 路由校验](../../tools/ci/check_ci_routing.py) 和 `python3 -m unittest discover -s tools/ci -p 'test_ci_*.py'`。

工作区仅用于 CI。每次检出前和任务结束时清空当前工作区，包括源码、`.git` 和编译产物。Git 参考仓库与 Cargo 下载缓存保存在工作区外。如需指定 Git 和 Cargo 缓存位置，在 Jenkins 节点上设置 `TGOSKITS_CACHE_DIR`，例如 `/srv/ci/cache/tgci`。确保 Agent 用户可写且路径在工作区外。省略时使用 `~/.cache/tgoskits-jenkins`。详见[缓存与清理](architecture.md#5-缓存与清理)。

### 自动创建与更新任务

主任务使用 Jenkins 原生的三个参数 `CI_REF`、`CI_SOURCE` 和 `TEST_SCOPE`。子任务另有 `CHECK_ID` 和 `PARENT_BUILD`。自动触发的提交和增量信息由桥接脚本写入 `CI_REF`，无需安装隐藏参数插件。手动运行只填普通分支名即可。

[部署脚本](deploy.py) 默认只打印离线计划。第一次接入时先把同一版本的流水线和脚本发布到部署分支。配置 `JENKINS_URL` 为控制器的 HTTPS 根地址或已建立的本地回环隧道地址，例如 `http://127.0.0.1:18080`。账号使用 `JENKINS_USER` 和 `JENKINS_API_TOKEN`，未设置时交互输入。部署账号需要查看和创建文件夹及任务、读取和更新任务配置、启动构建和查询结果的权限，还要能读取 Jenkins 的插件列表、节点信息和维护任务归档的健康报告。

```sh
python3 scripts/jenkins/deploy.py --plan
python3 scripts/jenkins/deploy.py --check --schedules off
python3 scripts/jenkins/deploy.py --deploy --schedules off
```

`--check` 和 `--deploy` 启动时，[`target_revision()`](deploy.py) 通过 `git ls-remote` 读取部署分支已发布的提交，整个命令使用同一个目标 SHA。只读核验也会检查本地 scripts/jenkins 目录是否干净并与已发布版本一致，避免把旧脚本误当作当前部署目标。运行这两条命令的机器需要能访问 GitHub 和 Jenkins。`--plan` 仍可离线运行。

`--check` 只读取远端。退出码 0 表示当前检查全部通过，2 表示需要处理配置、节点或巡检状态，1 表示读取或验证失败。`preflight()` 核对必需插件、八个 Agent 的在线状态、`linux` 标签以及每个 Agent 的四个 Executor。执行器数量偏离四个时会产生告警。同一任务出现重名参数时，检查和部署都会报出任务及参数名称并停止。请先在 Jenkins 删除重复定义，再执行检查。

`--deploy` 要求八个指定节点中至少有一个在线、带有 `linux` 标签且配置了至少一个 Executor。执行器暂时忙碌不影响预检。没有可用节点、必需插件未启用或维护任务正在排队、运行时，脚本在写入前以退出码 2 停止。只更新普通任务时允许部分节点离线。如果本次部署需要创建、刷新或重新运行 Maintenance，每个指定节点都必须在线、带有 `linux` 标签且至少有一个执行器，否则在写入任何任务前停止。脚本不会安装插件或更改节点配置。

预检通过后，[`main()`](deploy.py) 先补齐文件夹，再确认 Maintenance 巡检通过，随后更新日常子任务、夜间任务和 CI 总控。巡检失败时，后续任务保持原样，已创建的文件夹和维护任务会保留。

`--deploy` 会写入 Jenkins。先把 Jenkins 全局变量 `TGOSKITS_SCHEDULES` 设为预期值，启用时两条命令都传 `--schedules on`。该参数用于核对计时配置，不会改写 Jenkins 全局变量。发布前脚本核对本地分支、提交及 Jenkins 目录状态。

[任务定义模块](job_config.py)中的 `inspect_job()` 核对任务来源、参数、定时表达式、历史保留策略、串行设置和主任务的 Copy Artifact 授权清单。来源不符或已禁用的任务需要人工核查。如果任务 XML 中还配置了 SCM 轮询、Webhook 等非计时触发器，脚本会在写入前停止，列出任务和触发器类型，保留现有配置。默认拒绝改写任务定义。参数和策略差异显示为 `refresh`，部署脚本为新任务和缺少 `CI_REF` 的旧任务补齐字符串参数。部署测试任务时用 `CI_REF=register:<已发布提交>`，部署 AtomGit 调度任务时用 `CI_REF=register:`，只刷新 [properties()](https://www.jenkins.io/doc/planning/steps/workflow-multibranch/#properties-set-job-properties)，预期结果为 `NOT_BUILT`。脚本回读配置并保留任务历史，回读不符时停止。

升级前暂停 GitHub 触发、AtomGit 轮询和 Jenkins 定时调度，等待队列和在途任务排空。推送后直接运行 `--deploy`，也可以先用 `--check` 预览 `upgrade`。无需填写旧提交号。

长时间巡检期间可能又收到 Webhook。[`job_busy()`](deploy.py) 在部署派发任务时每 10 秒检查一次队列和运行状态，每个等待点最多等 15 分钟。等待超时后保留已验证的任务，等派发器空闲再运行 `python3 scripts/jenkins/deploy.py --deploy --webhook`，单独更新并核验派发器。`--check` 不等待空闲。遇到临时网络错误或网关故障时，每个只读请求最多尝试三次。写入配置和触发构建的请求只发送一次，若未收到响应，先在 Jenkins 核对实际状态。

部署程序沿本地 `HEAD` 的第一父提交历史查找 [启动脚本](pipelines/bootstrap.groovy)，按当前部署分支还原历史模板。仅当 Jenkins 中的脚本与仓库版本匹配时才原地更新。标准 GitHub SCM 夜间任务也会转为沙箱入口。自定义脚本、非标准 SCM 扩展、脱敏配置和忙碌任务都会阻止升级。写入前再次核对任务配置，写入后回读验证，保留构建历史。若浅克隆或历史重写导致旧脚本无法识别，请先核对本地历史和 Web 配置，不要强行覆盖。确认部署成功后恢复触发。切换系统任务分支仍按上文更新任务定义。

在 Jenkins 的 Git 配置中，保留一个远端，名称留空或填 `origin`。Refspec 留空即可，也可以显式填 `+refs/heads/*:refs/remotes/origin/*`。流水线需要取得控制提交和同仓库 PR 的头提交。若远端名称或抓取范围不符，部署脚本会在写入前报错，保留原任务配置。

`sync()` 单独核对维护任务的最近一次构建。配置一致时，只有最近一次构建的开始时间距今不足 24 小时、结果为 `SUCCESS`、八份 `health-<节点名>.json` 的节点名与 `audit_sha` 全部匹配、分级字段有效且没有阻断项时，才可能复用本次巡检。每份报告还必须提供布尔值 `host_check`，每台宿主机恰好一份为 `true`，且该报告的 Git `reference` 必须与目标 SHA 一致。通过以上检查才显示 `unchanged`。尚无构建、时间戳缺失或异常、巡检过期、上次未通过、报告缺失或版本不符时显示 `recheck`。任意新提交都会改变目标 SHA。任务已排队或正在运行时显示 `busy`。

`--deploy` 对 `recheck` 只发起一次手动巡检。[`audit_matches()`](deploy.py) 按这次请求分配的构建号回读报告。若执行期间分支更新，巡检检出了其他提交，即使构建成功，部署验证也会失败。核对目标 SHA 和报告后重新执行 `--check`。手动巡检不会执行定时清理，若上次失败发生在清理阶段，还需查看下一次定时任务的结果。

### 并发、超时和历史保留

主任务和五个常规子任务允许不同 PR 并发执行。Jenkins 会核对 PR 及试验分支的最新提交，发现旧构建已过期时停止该构建。手动重复提交会生成多个构建。应用、夜间回归、性能测试和维护任务各自串行。

| 范围 | 超时（分钟） |
| --- | ---: |
| GitHub 手动派发 `Jenkins / On demand` | 20 |
| GitHub 主干推送的 Jenkins 主任务（含镜像发布等待） | 300 |
| 其他主任务、应用、夜间回归、性能测试 | 240 |
| Preflight 子任务 | 75 |
| Workspace 和三个系统子任务 | 150 |
| 单项默认值 | Preflight 30，板测和 ArceOS 60，应用和夜间回归 120，其余 90 |

`timeout_minutes` 只计单项命令的运行时间。Preflight 最长 60 分钟，AxVisor 板卡基准测试最长 135 分钟，其他检查最长 120 分钟。节点排队、代码检出、制品传输和结果汇总占用流水线总预算，可能提前耗尽总时间。任务中断时会尝试生成失败报告并保留中断状态，节点失联时无法保证归档。构建历史最多保留 14 天、最近 30 次。主任务保留最近 30 次的附件，子任务保留最近 10 次的附件，Jenkins 自身保护的记录除外。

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

在 `impact.json` 中，`identity.SINCE_REF` 是触发时提供的提交，`merge_base` 是 Jenkins 核实的唯一分叉点。基准缺失、历史不完整、分叉点不唯一或普通分支推送提供的基准不在当前提交的历史中时，Jenkins 在 `fallback` 记录原因并执行完整计划。

在 `matrix.json` 中查看每项的 `command` 和 `since`。Clippy 和标准库测试共用一个比较基准。即使 `strategy` 为 `full`，Clippy 仍可按基准选包，此时 `std-tests` 执行完整白名单。两者的增量命令都带 `--fallback-full`，执行节点找不到基准时会扩大检查范围。

每个已生成报告的检查会尝试在同目录写入 `metrics.json`。`docker_image_id` 记录启动器在本机解析出的 Docker 镜像 ID，未解析时为 `null`。重跑时可比较两次记录，确认相同标签是否指向相同镜像。这个 ID 与配置中使用的镜像仓库摘要用途不同。其中 `queue_seconds` 记录当前检查等待执行器的时间，`checkout_seconds` 包括控制脚本准备和源码检出，`command_seconds` 包括容器启动、编译和执行。日志能识别时，`cargo_reported_seconds` 列出 Cargo 各次完成耗时，`sccache_hit_rate` 为命中次数除以命中与未命中次数之和。缺少样本时用空列表或 `null`，这些指标不参与通过判定。

每项检查归档时，Jenkins 控制台输出 `Timing [检查 ID]`。先看排队、检出和命令耗时，再用 `build`、`prepare-qemu-cases`、`qemu-run` 等已采集的阶段定位瓶颈。`cargo-sum` 是 Cargo 打印的各次完成耗时之和，可能与其他阶段重叠。不要把这些数值直接相加推算整条流水线的耗时。

`std-tests` 和 AxLoader QEMU 的宿主测试默认采用 `CARGO_PROFILE_TEST_DEBUG=line-tables-only`，保留回溯所需的文件和行号。容器内已有的显式设置优先。该设置不修改测试断言或 Release 内核配置。

排查编译缓存时，先用 `node` 确认宿主机，再对比 `executor`、`sccache_key` 和 `sccache_basedirs`。键值是启动器取得独占锁后的目录摘要，同一摘要在不同宿主机上对应不同数据。仅记录路径归一化是否启用，不记录绝对路径。检查 `sccache_size` 和 `sccache_max_size` 时注意它们保留了 sccache 输出的容量单位和舍入精度。读写错误、通用错误和超时分别见 `sccache_read_errors`、`sccache_write_errors`、`sccache_errors` 和 `sccache_timeouts`。缺少统计时为 `null`。

按 `node` 和 `check` 对照同一次构建中各检查的资源消耗。标准和 LVZ 容器在退出前由 [container_usage()](runtime/run_check.py) 读取独立 cgroup v2 的计数器。`cpu_seconds` 是所有进程累计的 CPU 秒数，`memory_peak_bytes` 是内存峰值，`io_stall_seconds` 是至少一个任务因 I/O 停顿的累计秒数。容器被强制停止、未提供独立计数器或使用 NixOS 入口时，相应指标可能为 `null`。

Workspace 在 [cargo.toml](checks/workspace/cargo.toml) 中将 `std-tests` 配置为单项检查。全量执行 `cargo xtask test`，增量执行 `cargo xtask test --since "$SINCE_REF" --fallback-full`。两种模式均使用一个容器，`cargo_jobs = 4` 限制 Cargo 的编译并发。手动选择时使用 `CHECK_ID=std-tests`。查看 `metrics.json` 的 `std_package_ms` 可比较各软件包的耗时。

标准和 LVZ 容器可在测例 TOML 中设置整数 `cargo_jobs`（1 到 64）覆盖节点默认值。Clippy 仍执行下述并发限制。Preflight 分别报告格式检查、同步检查和 AxVisor 控制层检查等结果。所有选中的预检项通过后才执行下游流水线。

Workspace 的 Clippy 使用 `--jobs 4`，在同一容器内同时执行最多 4 项检查。每个 worker 使用独立的构建目录，会增加磁盘和内存占用。夜间 Starry Apps 的 Clippy 仍逐项检查。

每完成一项检查，Jenkins 日志显示进度、包名、结果、耗时和 worker 编号。Jenkins 的 `metrics.json` 在收到进度记录后生成 `clippy` 字段。`completed` 和 `total` 分别表示已完成和计划检查数，失败后可能有未分发的检查。若日志中断，`completed` 取最新有效进度，`missing_records` 记录截至该进度缺失的条数。耗时统计只包含实际收到的样本。`workers` 表示启动的 worker 数量，`worker_ms` 按编号累计每个 worker 已完成的检查耗时。`slowest` 列出耗时最长的 10 项，`check` 对应原计划序号。`disk_bytes` 记录结束时 `target/clippy-workers` 的磁盘占用，无法读取时为 `null`。检查可并行执行，比较实际耗时请使用 `command_seconds`。

性能任务的 `metrics.json` 还记录 `host_load.start`、`host_load.end` 和 `host_load.cpus`。前两项分别是启动容器前和生成报告时的宿主机 1、5、15 分钟平均负载，最后一项是宿主机逻辑 CPU 数量。可对照同一台机器的多轮结果判断负载干扰，采样值不能代表整个测试期间的峰值。

日常和夜间 Clippy 默认每个 Cargo 进程最多并行 4 个构建任务。如果节点设置的 `CARGO_BUILD_JOBS` 更小，沿用更小的值。只有想单独覆盖这一设置时，才需要把 `TGOSKITS_CLIPPY_JOBS` 设为正整数。它只控制单个 Cargo 进程的并发度，不改变检查数量。

需要限制其他检查的编译并行度时，在 Jenkins 节点的环境变量中将 `CARGO_BUILD_JOBS` 设为正整数，例如 `4`。报告中的 `requested_cargo_jobs` 记录请求值。标准和 LVZ 容器的每个 Cargo 构建都会收到这个值。删除变量即可恢复默认设置。对比不同设置时，可按[并发与容量](architecture.md#12-并发与容量)记录同一批检查的耗时。

### 节点检查

维护任务的 `Fetch audit files` 阶段使用 Agent 上的命令行 Git 和 `git sparse-checkout` 获取巡检文件。该阶段共用 10 分钟预算，首次失败后最多重试一次。如果日志在 `Audit revision` 出现前中断，先检查该节点的 Git 访问和传输日志。两台主机随后并行维护。定时巡检先并行回收同机各节点的旧工作区，再开始共享缓存维护。工作区释放因锁竞争返回 75 时，原节点每隔 30 秒重试一次，最多两次。手动巡检只列出旧工作区。每台主机的镜像准备阶段最多 65 分钟，其余节点步骤每次排队和执行共用 10 分钟。部署脚本给手动巡检预留 90 分钟，包含排队和回读时间。终端的 `Previous maintenance build` 标记上次失败的记录，`Waiting for maintenance` 后的链接指向本次构建的控制台。等待超时后先按队列号确认任务状态。

定时维护期间，Git 仓库有活跃工作区或锁被占用时，先完成其他缓存维护和节点探测，再释放执行器，间隔 30 分钟补跑 Git，最多两次。可在 Artifacts 的 `pending/` 目录查看首次探测结果。以根目录的 `health-<节点名>.json` 为最终报告。最终报告仍有 `git_pending=true` 或缺失时，请检查原节点的维护日志，待空闲后重新巡检。

手动运行 `tgoskits-maintenance`，在 Artifacts 中查看八份 `health-<节点名>.json`。各节点检查 Docker、三种镜像和 OSTool 板型。巡检按主 CI 板测命令中的 `--board` 或 `--board=...` 汇总板型。板测命令指定的系统必须与流水线一致。巡检只在 `test-suit` 下对应系统的目录中查找板型，其他系统的同名配置不能替代缺失的配置。同一宿主机的四个 Agent 独立巡检，首个完成工作区租约检查的节点执行一次共享维护。该节点异常退出时，其余节点仍可归档各自的报告。该节点的报告包含 `host_check=true`，它还会启动本地镜像检查 QEMU 版本，检查工作区与缓存分区、Git 参考仓库及 Cargo 缓存用量。Btrfs 需要安装 `btrfs-progs`。容量、inode 或 Btrfs 元数据使用率达到 80% 时告警，达到 90% 时阻断部署。巡检不申请板卡，不自动下线节点。

每个 Agent 在本地标准镜像内以读写方式打开 `/dev/kvm`，调用 `KVM_GET_API_VERSION`。部署时八份报告均须包含整数 `kvm_api=12`。旧报告缺少该字段时需要重新巡检。这项检查不创建虚拟机，嵌套虚拟化和并发稳定性仍由实际运行验证。

同一次巡检的八份报告应具有相同的 `audit_sha`。维护任务比较同一宿主机内各节点的 `docker_daemon` 摘要，并在全部节点间比较三种镜像的 ID。同机 Docker 守护进程不同、两台主机共用同一守护进程、标准镜像或 LVZ 镜像缺失或版本不一致时，构建会标记为 `UNSTABLE`。NixOS 镜像缺失或版本不一致只告警。按日志中的节点名比较报告，确认需要更新的主机。每台主机先由一个可用节点更新标准和 LVZ 镜像，再由各节点分别检查。定时巡检会等待各节点的工作区检查结束。节点排队超时后，保留该节点工作区和引用，只让通过工作区检查的节点继续巡检。缺失报告会阻止部署复用本轮结果。若同机全部节点都不可用，该主机维护失败。手动取消会停止流水线。

部署脚本独立核对八份报告中的 `docker_daemon`、`standard`、`lvz` 以及两个镜像的引用。Docker 守护进程摘要同机必须一致，跨主机必须不同。标准镜像和 LVZ 镜像的 ID 均须为 `sha256:` 加 64 位小写十六进制字符，同一种镜像在八个节点上的引用和 ID 必须分别一致，标准和 LVZ 镜像不能指向同一个 ID。每台主机检查标准镜像的 QEMU 热切换能力，结果写入 `standard_qemu`。LVZ 镜像通过 `/opt/qemu-lvz/bin/qemu-system-loongarch64 --version` 检查程序能否启动，版本写入 `lvz_qemu`。部署要求两项记录都存在，并拒绝仍标记为 `git_pending=true` 的报告。字段缺失、格式错误或比对失败时，旧报告不能复用，新巡检不能通过部署验证。

部署脚本逐节点输出 `ERROR` 和 `WARNING`。巡检失败时，脚本会尝试读取对应构建的报告，单个节点读取失败不影响其他节点的诊断。报告中的 `blockers` 会使巡检标记为 `UNSTABLE`，部署仍要求巡检结果为 `SUCCESS`。`warnings` 供管理员排查，不阻断部署。例如，OSTool 服务无法查询会阻断部署，查询成功但缺少部分板型只告警。巡检只查询已注册板型，不验证板卡在线状态。[`health.py`](runtime/health.py) 把 `docker system df` 输出写入宿主机报告的 `docker_usage`，该统计失败只告警，磁盘使用率仍按阈值独立判定。镜像版本差异见 Maintenance 控制台。

两份 `host_check=true` 报告中的 `reference` 应与 `audit_sha` 一致，表示参考仓库能解析本次提交。`reference_kib` 和 `cargo_kib` 分别记录两种缓存的磁盘占用，单位为 KiB。`git_cache.active` 是有效借用引用数，`git_cache.unresolved` 是 Git 未识别的活动引用目录项数，`git_cache.runs` 是保留的构建记录数，`git_cache.last_gc_unix` 是上次成功回收的 Unix 时间戳，首次回收前为 `null`。

[资源检查](runtime/resources.py) 会在计划和检查阶段读取工作区与缓存分区的空间和 inode 使用率，在 Btrfs 上还检查元数据使用率。任务和巡检共用 [`disk()`](runtime/resources.py)，按未舍入的最高使用率判断。80% 起提示，85% 起尝试清理过期或超出预算的空闲缓存，同一主机五分钟内最多一次。清理后仍达 90% 时阻止常规检查启动，仍达 95% 时计划和自检也会失败。维护任务仍可运行。此策略不修改节点在线状态，也不终止正在运行的检查。

维护任务在每台宿主机上运行一次 [`resources.py maintain`](runtime/resources.py)，先检查 Cargo 下载、sccache 和 Zephyr 源码，再预热固件和镜像索引。手动巡检预览待回收目录，定时任务追加 `--delete-expired` 执行回收。任务启动前因磁盘压力触发的清理只处理本地文件，不发起下载。

回收后仍有超额占用时，巡检报告剩余超额量，维护任务标记为 `UNSTABLE`。预览按可回收量估算剩余超额量。使用中的文件和受保护文件继续保留。缓存路径检查异常时，健康报告会记录告警，其他探测继续执行。

各类缓存独立巡检。一类缓存配置错误时，其他缓存仍会继续维护。它们共用 [`evict_idle()`](cache/cache.py) 的过期和超预算回收规则。如果 `du` 无法统计下载目录，或 Docker 无法确认目录是否被挂载，脚本会保留对应目录，继续检查其他目录。维护任务遇到错误会标记为 `UNSTABLE`。任务启动时以清理后重新读取的磁盘和 inode 使用率决定是否放行。

### Docker 镜像更新与版本固定

向 `dev` 或 `main` 推送时，[镜像发布](../../.github/workflows/container-publish.yml)和 Jenkins 派发独立启动。[主任务](pipelines/pipeline.groovy)调用 `publishedImages()` 检查当前输入对应的标准和 LVZ 镜像，缺少任一镜像时释放执行器，最多等待 60 分钟。就绪后使用同一组摘要生成计划。PR 和手动测试不发布镜像。

[维护任务](pipelines/system/maintenance.groovy)在北京时间每天 10 点运行，需要启用 `TGOSKITS_SCHEDULES=true`。手动巡检和部署巡检会更新标准与 LVZ 镜像。`--check` 只核对配置。每次新构建独立检查这两种镜像的版本。

定时巡检在必需镜像就绪后，用剩余时间预热四种架构的 [StarryOS QEMU 镜像](../../tools/containers/starry)。预热按架构校验离线资源，不改动标准镜像的 `latest`。Docker 分区用量、inode 或 Btrfs 元数据用量达到 80%，或扣除重型构建预留空间后不足 8 GiB 时，跳过新的预热下载。可在巡检日志中查找 `Docker ready: starry-` 或 `WARNING: optional`。

只有 StarryOS 系统 QEMU 使用预热结果。每次巡检按宿主机归档 `starry-ready-<host>.json`。主任务读取最近一次成功巡检的所有记录，逐个架构核对两台主机上的镜像摘要，并在生成计划的主机复核镜像 ID、标准镜像摘要、构建脚本和资源清单。缺少记录或版本不一致时，该架构选标准镜像。父计划将选中的摘要存入 `matrix.json`，单项重跑和补测沿用该摘要。若巡检后执行主机上的镜像被删除，按普通构建的下载时限补齐。

[镜像管理脚本](runtime/docker_images.py)复用[镜像发布规则](../../tools/ci/ci_images.py)。标准镜像的输入包括 Dockerfile、工具链和 QEMU 校验脚本。LVZ 镜像的输入包括其 Dockerfile 和标准镜像的仓库摘要。控制提交中的输入变化时立即重新查询 GHCR。输入不变时，同一宿主机在 5 分钟内复用查询结果，手动和定时巡检始终重新查询，各台主机校验通过后立即更新本地查询记录。主任务将仓库摘要写入 `matrix.json`，子任务、单项重跑和失败补测沿用原计划。若选中的归档记录仍使用 `:latest`，Jenkins 会停止执行。此时需重新发起完整构建，生成带镜像摘要的新计划。

在 Maintenance 的 Artifacts 中查看 `docker-refs.json` 确认本轮目标。两台主机并行准备镜像，每台只占用一个现有执行器。普通构建只补齐实际需要的镜像，同一主机的并发请求共用目录锁。下载前检查 Rootless Docker 和 Docker 数据分区，分区容量、inode 或可检测的 Btrfs 元数据使用率达到 90% 时拒绝下载。每台主机在巡检时依次准备标准和 LVZ 镜像，两者共用 60 分钟。首个镜像用时较长时，第二个镜像只能使用剩余时间。拉取超时时，主机报告的 `blockers` 和部署终端会显示镜像类型和超时秒数。已缓存的目标仍会接受校验。

普通构建单次下载最多 8 分钟。下载超时或 Docker 拉取命令失败后，同一主机上的普通构建对这个缺失摘要暂停重试 60 秒。其他摘要和巡检不受该限制。每个测例的镜像准备限时 10 分钟，完成后才开始计算测例的超时。

普通构建首次使用标准镜像时验证 [QEMU 热切换](../../tools/containers/check-qemu.sh)，使用 LVZ 镜像时验证专用模拟器能启动。只有巡检可以把未固定版本的本地 `latest` 切到校验通过的镜像。标准镜像切换前还须通过 KVM 检查，每个节点的巡检也单独验证 KVM 权限。查看日志中的 `Docker pull`、`Docker updated` 和 `Docker ready` 可以区分补拉、切换和确认版本。容器按本机 ID 启动，更新时已有容器继续运行。

GHCR 暂时不可用或新镜像尚未发布时，新计划只复用与当前输入标签匹配的缓存摘要。本地 `latest` 无法证明镜像的构建输入。必需镜像没有匹配摘要时，计划会失败。请检查对应镜像是否已发布，或手动指定已验证的摘要。只用标准镜像的任务仍可在 LVZ 镜像缺失时运行。已锁定的摘要下载或校验失败时，检查会明确失败，保留原有标签。巡检遇到更新错误会标记为 `UNSTABLE` 并继续收集节点报告。

仅定时巡检会在拉取前回收旧镜像。Jenkins 记录自己拉取的摘要和最近使用时间。闲置满 24 小时后，巡检会核对 Docker 服务和本地镜像 ID，保留本轮目标、当前缓存摘要、有标签或其他摘要的镜像，以及任何容器仍在引用的镜像。已停止的容器也算引用。日志中的 `Docker retired` 会列出已回收的摘要。手动巡检和部署不回收镜像，升级前已存在的镜像也不会被自动接管。

需要固定版本或回滚时，在 Jenkins 全局环境变量中设置 `TGOSKITS_STANDARD_DIGEST` 或 `TGOSKITS_LVZ_DIGEST`。值为 `sha256:` 后接 64 位小写十六进制数。固定摘要优先，缺少时自动按该摘要下载，保留现有的 `latest` 标签。清空对应变量可恢复自动选版。调整后手动运行巡检，核对 `standard_reference`、`lvz_reference` 和实际镜像 ID。NixOS 专用镜像沿用手动准备流程。

以下命令通过 Jenkins 使用的 Rootless Docker 查询当前本地标签的仓库摘要。选择摘要时只取 `@` 后的部分，避免误填 Docker 本机镜像 ID。

```bash
sudo -u tgci docker -H "unix:///run/user/$(id -u tgci)/docker.sock" \
  image inspect --format '{{json .RepoDigests}}' \
  ghcr.io/rcore-os/tgoskits-container:latest \
  ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest
```

### AxVM 的 Zephyr 客户机缓存

AxVisor 检查的 `suite` 声明了 AArch64 的 `axvm` / `vcpu_runtime` 时，受信任构建会自动使用[客户机输入清单](../../components/virtualization/axvm/tests/guests/virq/inputs.toml)。无需添加 Jenkins 全局变量。每台宿主机首次执行时按需准备，后续执行器共享以下只读挂载。

- `assets/sources/<提交>/source` 保存深度为 1 的检出。宿主机检查提交号、工作树和 Git 对象完整性，发现损坏时在临时目录重新拉取并验证，再替换空闲副本。健康报告的 `zephyr_kib` 单独统计占用。定时维护回收空闲超过 14 天且没有租约或容器挂载的版本。
- `assets/blobs/<SHA-256>/data` 保存 ARM GCC 压缩包，和系统镜像共享容量预算。容器校验压缩包后在自己的工作区解压。Python 虚拟环境和编译产物也归该工作区所有。

PR 不挂载这两项。宿主机无法准备某一项时，客户机脚本自行获取该项并校验，其他可用缓存仍可使用。维护任务不提前下载这两个大文件。

### 自动缓存固件和镜像

[输入准备脚本](cache/input_cache.py)负责确定测例需要的固件和镜像，给容器提供只读副本或本地下载服务。[文件缓存](cache/blob_cache.py)按 SHA-256 复用文件，统一处理下载、校验、重试和占用空间。固件、系统镜像和 ARM GCC 压缩包统一通过 [acquire()](cache/asset_store.py) 获取，按摘要复用 `assets/blobs/` 下的文件。只读请求仅使用已经校验的本地文件。

[版本管理脚本](cache/asset_store.py)为每个镜像的架构和名称保留一个当前入口 `images/<arch>/<name>`。固件、工具链和源码分别使用 `firmware/<文件名>`、`toolchains/arm-gcc` 和 `sources/zephyr`。下载和校验成功后才切换链接。仍有任务读取的旧版会等到释放后再回收。多个名称共用同一份文件时，最后一个引用消失后才能删除。重跑指定旧版镜像的任务只临时使用旧版。固件、ARM GCC 和 Zephyr 使用控制快照所属构建的启动时间决定更新顺序。延迟启动的子任务和 GitHub 失败重跑都沿用原主构建的缓存时间戳，可以读取旧版，但不会覆盖较新构建已发布的入口。回收文件后，维护任务把原链接改名为 `.evicted-<名称>`，保留发布时间和目标摘要。该标记不占用资源文件的空间，也不阻止回收。相同构建可以恢复同一版本，更新的构建可以发布新版本。

[宿主机健康报告](runtime/health.py)中的 `asset_paths` 记录元数据、下载文件和 Zephyr 源码对应的目录，相对于 `TGOSKITS_CACHE_DIR`。查看两份 `host_check=true` 的报告即可核对各宿主机选用的路径。报告中的路径表示当前配置会使用该位置，目录可能尚未创建。

资源缓存只使用 `assets/`。缺少资源时按当前清单重新获取。其他目录不会被自动导入或删除。

[维护任务](pipelines/system/maintenance.groovy)在每台宿主机上选一个节点，按所检出提交的清单预热固件并刷新镜像索引。直接运行 Jenkins 也能按需补齐资源。首次下载需要宿主机能访问上游。[维护脚本](cache/input_cache.py)会逐项核对固件和索引。若驱动清单缺失或无法解析、固件不齐或没有可用的镜像索引，控制台会用 `Missing build inputs` 列出缺项，Jenkins 将本次维护标记为 `UNSTABLE`。已校验的固件和有效期内的索引可以离线复用。

| 资源 | 获取和校验 | 在任务中的使用方式 |
|---|---|---|
| AIC8800 固件 | [firmware_manifest()](cache/input_cache.py) 与[驱动构建脚本](../../drivers/net/aic8800/build.rs)共用 [firmware.sha256](../../drivers/net/aic8800/firmware.sha256) 中的仓库、固定提交和 SHA-256。维护任务会预热缓存，也可以从 `assets/metadata/aic8800/` 导入本地文件 | 已校验的文件以私有副本只读挂载到 `/tmp/aic8800`。仅非 PR 构建可向宿主机请求缺少的文件 |
| 镜像索引 | [registry()](cache/input_cache.py) 合并 tgosimages 默认索引和子索引，按名称与版本保留第一条。每 24 小时刷新，遇到 HTTP 429 遵守共享等待期，其他刷新失败后等待 5 分钟再试 | 刷新失败时只复用距上次更新未满 7 天且校验通过的旧索引。限流期间没有可用索引时，容器通过本地服务查询。其他情况下没有可用索引时，沿用工具默认配置。写入索引时空间或配额不足会阻止容器启动 |
| 镜像压缩包 | [open_blob()](cache/blob_cache.py) 在首次请求时下载，按 SHA-256 加锁并校验，通过后原子替换。再次使用前重新校验，损坏后重新下载 | [容器内的镜像服务](runtime/docker_run.py)只向宿主机请求当前索引中已有的摘要。[axbuild](../../tools/axbuild/src/image/storage.rs)继续校验并独立解压 |

[容器启动脚本](runtime/docker_run.py) 为标准、LVZ 和 NixOS 测试容器统一准备固件。新增检查无需登记测例 ID。计划生成阶段跳过固件准备。

PR 检查由宿主机按 `CONTROL_DIR` 中的可信清单筛选并校验已有固件，复制后立即释放缓存读锁。容器只能读取本次检查的副本，不能访问共享输入目录或宿主机下载服务。若缓存缺失、文件损坏或 PR 更新了固件版本，容器内的驱动仍按自己的清单校验并按需下载，可能遇到上游限流。可以先运行维护任务预热可信清单中的固件。

固件和系统镜像分开准备。Preflight、Workspace、基准测试准备阶段、各组的 `host.toml` 检查、使用预置根盘的 StarryOS 系统 QEMU 和 NixOS 专用容器只准备固件，不启动系统镜像服务。

[mount_inputs()](cache/input_cache.py) 为带有固件清单的受信任构建设置 `AIC8800_FIRMWARE_OFFLINE=1`。已有可用文件时设置 `AIC8800_FIRMWARE_DIR=/tmp/aic8800`，缺文件时通过 `AIC8800_FIRMWARE_SOCKET` 提供该任务专用的 Unix 套接字。如果清单有效但宿主机准备固件失败，容器内的驱动可以按需下载。磁盘空间或配额不足、清单无效时仍保持离线。已启动的固件服务返回下载错误时，驱动也不会绕过共享限流。无需修改 Jenkins 全局变量。启动检查时只读取现有固件，其他任务正在下载的文件也按缺项处理。纯 Python 自检即使遇到空缓存也不会请求固件。

回放尚未引入 `firmware.sha256` 的旧驱动提交时，宿主机仅按可信清单提供已校验的副本，保留旧驱动自己的下载策略。受信任构建在启动时一次性读取工作区和控制快照的固件清单。任一清单解析失败时，宿主机不会使用部分条目，容器保持离线。维护任务遇到无效清单会报告失败。

实际编译 `aic8800` 时，[构建脚本](../../drivers/net/aic8800/build.rs)依次校验已有构建产物、挂载目录和源码内的固件。只有仍然缺失的文件才会触发请求。[firmware_server()](cache/input_cache.py) 只接受启动时记录的缺项摘要，由宿主机查缓存或下载。构建脚本再次校验收到的内容，失败时报告文件名并退出。未启用离线模式的本地构建保留原来的下载行为。

多个任务发现同一文件缺失或损坏时，会先释放读锁，再通过 `writer` 文件选出一个下载或修复任务。[open_blob()](cache/blob_cache.py) 在写锁转为读锁期间锁住缓存根目录，防止清理任务在首次读取前删除文件。随后多个任务可以同时读取这份文件。

巡检先校验并锁住当前驱动清单里所有仍有效的固件，再补齐缺项并清理缓存。即使断网，超过 14 天未使用但仍在清单里的有效固件也会保留。若清单缺失或无法解析，巡检会报告异常并跳过这次输入缓存清理。

磁盘、inode 或 Btrfs 元数据使用率达到 85% 时，[资源检查](runtime/resources.py)会尝试回收空闲缓存，同一宿主机每五分钟最多执行一次。Cargo、sccache、Zephyr 和构建输入分别处理，某项失败时继续检查其余缓存。构建输入的 [pressure_sweep()](cache/input_cache.py) 只使用本地文件，预览时保留临时下载。这次清理和每次下载前的空间检查使用相同的固件保护规则。[firmware_snapshot()](cache/input_cache.py) 从[流水线脚本快照](pipelines/pipeline.groovy)读取固件清单，源码检出前也能识别需要保留的文件。PR 只使用这份可信清单，其他构建还会保护当前工作区清单里的固件。没有可用清单或解析失败时，磁盘压力清理只回收无人写入的临时文件。

[mount_inputs()](cache/input_cache.py) 在启动容器前记录受保护的固件摘要。镜像下载即使需要腾出空间，也会跳过这些固件。非 PR 任务还会对已缓存的工作区固件持有共享读锁，防止使用其他版本清单的并发任务将其删除。任务退出时释放读锁。其余文件不足以满足空间预留时，镜像服务返回 HTTP 507。

工作区已有 `tmp/axbuild/.image.toml` 时，宿主机跳过默认镜像索引和镜像服务，仍会准备固件。PR 检查也不挂载镜像服务。

使用默认镜像服务时，[archive_server()](cache/input_cache.py) 为每次检查固定一份索引。容器通过同一个只读挂载的 Unix 套接字 `/tmp/jenkins-archive.sock` 获取索引和对应压缩包，无需单独挂载索引文件。[image_registry()](runtime/docker_run.py) 在容器内通过回环地址向 axbuild 提供 HTTP 接口。任务结束后关闭服务并移除临时配置。宿主机按摘要复用压缩包，每个工作区独立保留可写镜像，具体更新规则见[镜像管理](../../docs/docs/build/image.md#更新规则)。

[launch()](runtime/docker_run.py) 在准备固件前开始处理取消信号。准备期间收到 `SIGTERM`、`SIGINT` 或 `SIGHUP` 时，启动脚本会中断下载或锁等待，释放已取得的锁并清理本次任务的临时副本。强制终止进程的 `SIGKILL` 无法触发这些清理步骤。

Docker 启动后，[run_container()](runtime/docker_run.py) 只使用本次调用的 `--cidfile` 中的完整容器 ID。[stop_container()](runtime/docker_run.py) 按该 ID 请求停止，再用 `docker ps -a` 确认容器已自动移除。查询失败或仍能查到容器时，脚本最多执行三轮停止和核对。若三轮后仍无法确认，日志会给出容器 ID，便于在对应宿主机上核查。若始终未读到完整 ID，取消时会告警。

宿主机访问 `raw.githubusercontent.com` 收到 HTTP 429 时，[open_raw()](cache/blob_cache.py) 按 [Retry-After](https://www.rfc-editor.org/rfc/rfc9110.html#section-10.2.3) 的秒数或日期计算下次请求时间，在日志里显示 UTC 时间。响应头缺失、无效或时间已到时，默认等待 60 秒。同一宿主机上的检查和维护任务通过 `assets/metadata/raw-github/retry-until` 的修改时间共享这个期限，期间可以使用已有缓存和本地固件。到期后的下次请求会重新尝试。若检查因缺少固件失败，可在到期后运行 `tgoskits-maintenance` 核对两台主机，再重跑失败的检查。

限流记录写入失败时，当前进程会记录告警并在内存中保留等待期限，其他进程可能无法读取该期限。若启动检查时没有可用的默认镜像索引且仍在限流期，[容器内的镜像服务](runtime/docker_run.py) 会向宿主机查询。等待期内返回 HTTP 429 和剩余秒数，到期后的下一次索引请求会尝试刷新。刷新成功后，[archive_server()](cache/input_cache.py) 为该任务固定索引，后续镜像下载继续走宿主机缓存。

宿主机下载遇到其他网络故障、内容截断或 SHA-256 不匹配时，同一摘要的请求共用等待期，镜像压缩包等待 10 秒，固件等待 60 秒。只有实际下载失败才重新计时。镜像服务在等待期间返回 HTTP 503，容器按 [axbuild 的重试策略](../../tools/axbuild/src/support/download.rs)继续请求本地服务。等待期过后，第一个获得写锁的请求重试下载。

健康报告中的 `inputs_kib` 记录 `$TGOSKITS_CACHE_DIR/assets/blobs/` 的磁盘占用。宿主机按固件、镜像压缩包、ARM GCC 压缩包和未完成下载的文件大小计算预算，默认 20 GiB，可用正整数 `TGOSKITS_INPUT_CACHE_GIB` 调整。定时巡检和磁盘压力清理会回收空闲超过 14 天或超出预算的文件。索引保存在 `assets/metadata/images.toml`，不参与这项回收。

手动巡检 [maintain(delete=False)](cache/input_cache.py) 会补齐缺失固件并按需刷新镜像索引，对回收项只做预览。手动和定时巡检都会校验固件版本入口和回收标记。手动预热只写入按摘要存储的文件，保留当前版本入口。发布入口失败时保留已校验的文件，后续可以直接重试发布。下次正常构建或定时维护校验通过后才切换入口并回收空闲旧版本。若已有 `part` 或 `images.part`，巡检使用独立的临时文件，校验成功后才替换正式文件。即使下载失败，原有的临时文件也会保留。固件新旧两份临时文件都占用缓存预算。

[下载前的空间检查](cache/blob_cache.py)同时考虑缓存预算和所在分区的可用空间，保留至少 10% 的分区容量。已知文件大小时一次预留，未知时按块预留。普通下载会在检查空间前清理同一摘要下已中断的下载。

定时巡检、磁盘压力清理和普通下载预留空间时，[inventory()](cache/blob_cache.py) 在缓存根目录锁的保护下，尝试取得每个有临时文件的条目的共享锁。若有任务正在写入，清理会跳过该条目。若只有任务在读取已校验的固件，清理可以回收同目录下的旧 `part` 文件。删除完整文件仍需独占锁，无法确认固件清单时保留完整文件。

缓存目录的修改时间记录最近一次使用时间。清理临时文件后，[inventory()](cache/blob_cache.py) 会恢复原时间，保留完整文件的过期日期和回收顺序。[open_blob()](cache/blob_cache.py) 在命中缓存时通过根目录共享锁更新时间，避免清理覆盖并发读取的记录。

若还需要空间，[`admit_download()`](cache/blob_cache.py) 按最近使用时间从早到晚锁定空闲文件，先估算能释放的空间。若预计无法满足本次预留，保留已有完整文件。若预计足够，每回收一个文件就重新检查，空间足够即停止。预留结束后释放清单锁，再把本次回收导致的失效链接改为 `.evicted-` 标记，保留原发布时间。链接处理失败时记录告警，留待定时巡检重试。空间或配额不足时，固件准备会记录告警并保留能挂载的文件，已通过资源检查的任务仍可启动。巡检会报告缺项。镜像服务仍返回 HTTP 507。

收到 HTTP 507 后，容器会重试本地镜像服务。[fill()](cache/blob_cache.py) 将上次预留失败时的文件大小保留 45 秒。期间每次请求都先在本地检查容量，空间恢复后可以立即重试。超过 45 秒后，下一次请求会重新检查磁盘余量，并按上游返回的新长度预留空间，避免错误的 `Content-Length` 长期阻止下载。文件长度未知时仍按块预留。若文件系统在预分配或写入时才报告空间或配额不足，宿主机会尝试记录失败时间，等待 45 秒再重试。

### 复用 Rust 下载与编译结果

同一宿主机的 Agent 使用相同的本地 `TGOSKITS_CACHE_DIR` 即可默认共享 Cargo 下载。安装 sccache 后，下一次检查会自动使用它。无需在 Jenkins 添加两个开关，也无需新增 Pipeline、插件或重建镜像。只让可信任务使用这些可写目录。

| 功能 | 默认行为 | 需要关闭时设置 |
| --- | --- | --- |
| Cargo 下载 | 每台主机按工具链共享下载和包锁。每项任务保留独立的 `target/` | `TGOSKITS_CARGO_SHARED=false` |
| 编译缓存 | 检测到 `$TGOSKITS_CACHE_DIR/bin/sccache` 可执行时只读挂载到检查容器。常规 StarryOS QEMU 按架构复用，标准库测试按检查 ID 复用，`axvisor-qemu-axtest-aarch64`、`axloader-qemu-x86-64` 各自按测例复用，其余按执行器复用。专用目录忙时尝试当前执行器目录，仍忙则直接编译 | `TGOSKITS_SCCACHE=false` |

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

运行一次 `tgoskits-maintenance`，按[节点检查](#节点检查)核对两份 `host_check=true` 报告中的 `cargo_shared`、`sccache_enabled`、`sccache_version`、`sccache_kib` 和 `sccache_limit_kib`。默认未安装时，巡检报告 `sccache_enabled=false`，任务使用普通编译。若显式设置 `TGOSKITS_SCCACHE=true`，缺少可执行文件会触发巡检告警。

复测专用缓存时，在同一宿主机上对比同一提交、同一测例的两次可信构建。即使 Jenkins 换了执行器或分配了带 `@2` 的工作区，同一检查也能复用编译缓存。首次构建或调度到另一台主机时可能没有命中。若看到 `sccache disabled` 或 `sccache startup failed`，该任务会使用普通编译。容量与清理规则见 [Rust 缓存](architecture.md#52-rust-缓存)。

常规 StarryOS QEMU 默认设置 `CARGO_PROFILE_DEV_DEBUG=0`，减少宿主工具的调试信息，保留调试断言和内核的 release 配置。容器中已有的显式设置优先。Jenkins 的系统 QEMU 任务设置 `AXBUILD_DISABLE_ROOTFS_CACHE=1`，保留基础镜像和用例独立写盘，省去注入后的缓存副本。工作区回收时这份副本也会被删除。本地 `cargo xtask` 默认行为不变。

[性能统计](reports/metrics.py)在 `metrics.json` 里记录以下时间，单位为秒。缺少计时的环节不显示。

- `axbuild_seconds` 按阶段累计内核构建、用例准备和 QEMU 执行时间。并行任务的累计时间可以超过实际用时，`build` 与 Cargo 计时也有重叠。
- `qemu_asset_seconds` 单独列出根盘复制、构建环境提取、C 用例编译和文件注入等步骤。它们包含在 `prepare-assets` 中，不能重复相加。GitHub Check 的 Metrics 最多显示其中最慢的四步。
- `qemu_slowest` 保留耗时最长的 10 次具名 QEMU 运行。

[宿主机缓存预算](cache/cargo_cache.py)按共享缓存根目录分别计算。默认配置即可启用。若要调整，在同一宿主机的所有 Agent 上使用一致的正整数值，单位为 GiB。

| 资源 | 默认预算 | 可选变量 | 健康报告中的占用与预算 |
|---|---:|---|---|
| Cargo 下载 | 20 GiB | `TGOSKITS_CARGO_CACHE_GIB` | `cargo_kib`、`cargo_limit_kib` |
| AxVisor Web UI 的 npm 下载 | 2 GiB | `TGOSKITS_NPM_CACHE_GIB` | `npm_kib`、`npm_limit_kib` |
| sccache 编译结果 | 80 GiB | `TGOSKITS_SCCACHE_GIB` | `sccache_kib`、`sccache_limit_kib` |

AxVisor 的非 PR 任务按 `kernels/axvisor/web-ui/package-lock.json` 的内容在同一宿主机复用 npm 下载。首次安装或锁文件变化时需要联网。PR 仍使用私有缓存。所有任务各自安装 `node_modules`，不共享 npm 配置和调试日志。

在 AxVisor 检查里，[安装重试脚本](runtime/npm_ci.py)只对 `npm ci` 的 `ECONNRESET`、`ETIMEDOUT`、`EAI_AGAIN` 和 `ESOCKETTIMEDOUT` 额外重试一次。重试成功后继续执行原测试，失败则保留最后一次退出码。遇到校验错误或测试失败直接报错。若 axbuild 安装依赖时连接持续被重置，GitHub Checks 会显示 `npm ci · ECONNRESET`。

每个 sccache 实例仍使用 5 GiB 的本地限制。宿主机预算在定时巡检或磁盘压力清理时执行，构建期间可以暂时超出预算。上线前可手动运行 `tgoskits-maintenance`，在日志中查找 `Managed sccache-v1` 和 `Over budget sccache-v1`，预览将回收的目录。健康报告统计整个目录的磁盘占用，回收只计算受管目录。

清理先处理过期缓存，仍超额时按最后使用时间从旧到新回收整个空闲目录。超额时即使空闲不足 14 天也可能回收，下次使用需要重新下载或编译。正在使用的目录会保留。若可回收空间不足，维护任务报告剩余超额量。

### 每台宿主机共享 Git 对象

同一台宿主机的 Agent 使用同一个用户和同一个本地缓存目录。需要命令行 Git、Bash、`flock` 和 `sha256sum`。当前 [Job DSL](pipelines/jobs.groovy) 使用公开的 HTTPS 仓库。获取巡检文件和同步缓存时，命令行 Git 直接读取 SCM 的 URL。私有仓库需要为 Agent 配置非交互式读取权限。不要在 URL 中写入令牌。只有同一信任边界内的两个项目镜像可以共享缓存。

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

独立检出时可以没有 `alternates` 文件。若日志显示 `Retrying pinned SCM checkout` 或 `Git history validation failed`，当前任务会绕过缓存，按同一 SHA 重试。引导阶段的浅拉取和按需读取文件各限时 90 秒，超时后为本机缓存回退和重试留出时间。若 GitHub 拉取失败，`Using pinned bootstrap from the Git cache` 表示已从本机读取指定版本的引导代码，`verified pinned revision after GitHub fetch failed` 表示已校验并复用指定提交。两条日志对应不同阶段。计划节点无法复用缓存时会用 HTTP/1.1 独立重试。更新 [引导脚本](pipelines/bootstrap.groovy) 后，两个分支共用的日常任务只需部署一次。

| 日志或报告 | 含义 |
| --- | --- |
| `REVISION_UNAVAILABLE` | 同步后仍找不到指定提交。检查是否发生强推或删分支，检出只重试原 SHA |
| `Git cache damaged` 或 `git_cache.state=degraded` | 完整性检查确认损坏，暂停新增借用 |
| `Git repair deferred` | 等待在用的工作区退出，或等待下次检出或巡检重试 |
| `Git cache restored` | 已验证并替换仓库，下一次巡检应显示 `git_cache.state=ready` |

当 `git_cache.unresolved` 大于零时，检查裸仓库的 `refs/jenkins/active/`，确认是否有未结束的 Git 操作、残留锁或损坏引用。健康探测只记录告警，状态显示 `blocked`。若同时存在修复请求，状态仍显示 `degraded`。维护任务持有仓库锁后若仍发现无法识别的目录项，会停止本次 Git 回收或替换并报错。脚本不会自动删除这些目录项。

自动修复无需打开定时任务。借用失败后，流水线用独立检出的源码执行 [`seed --verify-cache`](cache/git_reference.py)，检查已有缓存中的对象内容。确认损坏且没有工作区借用时立即重建。重建期间需要额外容纳一份裸仓库的临时空间，成功后只保留一份。长期处于 `degraded` 时，先看 `git_cache.active`，再检查 Git 远端、磁盘空间和[恢复条件](architecture.md#54-升级与故障恢复)。

### 定时任务

定时巡检会回收异常退出后留下的工作区源码与编译产物。启用前先手动运行维护任务，检查日志里的 `Old workspace lease`，确认这些目录仅存放 CI 临时文件。超过 24 小时且通过[归属与挂载检查](architecture.md#5-缓存与清理)的工作区才会清理。遇到 `Invalid workspace lease` 或 `Workspace recovery deferred` 时，按节点和记录核实占用情况。

定时任务默认关闭。需要时设置 Jenkins 全局变量 `TGOSKITS_SCHEDULES=true`，再分别运行对应任务刷新计时配置。按北京时间，主任务每天 00:00 执行全量 CI，Starry Apps、AxVisor Nightly、Benchmarks 和维护任务分别在 02:00、03:20、05:40 和 10:00 启动。也可以使用 [部署脚本](deploy.py) 比对并刷新有差异的任务。

[缓存回收](cache/cache.py)在预览和删除前都会检查宿主机挂载点。包含挂载点的目录保留，不计入可回收空间。定时维护会删除空闲超过 14 天的 Cargo、sccache、Zephyr 和构建输入缓存目录，并检查 Cargo 下载、sccache 和构建输入预算。Git 缓存空闲时释放超过 24 小时的构建记录，首次及距离上次成功回收超过 7 天时执行 Git GC。若 Git 锁被占用或工作区仍在借用缓存，负责维护的 Agent 每隔 30 分钟重试一次预热和回收，最多重试两次。等待期间释放执行器。该节点在 Git 尝试结束后再维护其他缓存并发布健康报告。关闭定时任务后，Git GC 和残留工作区巡检停止自动运行，磁盘压力触发的空闲缓存回收仍生效。定时维护使用 SCM 配置的分支，正式迁移时需确认分支，并避免和 GitHub 定时任务重复执行。

### Jenkins 测试清单

测试清单统一放在 `scripts/jenkins/checks/`，流水线和任务定义统一放在 `scripts/jenkins/pipelines/`。Jenkins 从检出的提交读取下列 TOML。GitHub App 在 Checks 中展示计划和检查结果。手动构建和定时任务不需要 GitHub Actions 触发。

| 任务 | 清单 |
| --- | --- |
| Preflight | [common](checks/common/) 中的格式、文档、静态检查及 Jenkins 回归 |
| Workspace | [workspace](checks/workspace/) 中的 Cargo、组件、工具和[宿主机检查](checks/workspace/host.toml) |
| ArceOS | [QEMU](checks/test-suit/arceos/qemu.toml)、[实板](checks/test-suit/arceos/boards.toml)、[宿主机](checks/test-suit/arceos/host.toml) |
| StarryOS | [QEMU](checks/test-suit/starryos/qemu.toml)、[实板](checks/test-suit/starryos/boards.toml) |
| AxVisor | [QEMU](checks/test-suit/axvisor/qemu.toml)、[实板](checks/test-suit/axvisor/boards.toml)、[宿主机](checks/test-suit/axvisor/host.toml) |
| 应用夜间测试 | [StarryOS](checks/apps/starry/) 由 `tgoskits-starry-apps` 执行，[AxVisor](checks/apps/axvisor/) 由 `tgoskits-axvisor-nightly` 执行 |
| 性能夜间测试 | [benchmarks](checks/benchmarks/) 中的预构建、性能测试和配套检查 |

[计划生成器](planning/matrix.py) 的 `catalog()` 按相对路径排序并递归读取各目录内的 TOML。日常 CI 只读取 `common/`、`workspace/` 和 `test-suit/` 下相应的系统目录。应用和性能任务由 Jenkins 定时或手动触发，开启定时需要 `TGOSKITS_SCHEDULES=true`。手动指定 `APPS` 或 `ARCHES` 时，沿用 StarryOS 应用筛选，跳过无关宿主机回归。重跑迁移前的提交时使用原有清单和任务范围。

### 在本地选择检查

在仓库根目录运行 `cargo xtask ci test --list` 查看日常检查。默认排除实体板卡，`--include-board` 包含已启用的板测。实际执行板测前设置 `OSTOOL_SERVER`。本地按清单顺序运行原始命令，遇到失败即停止，不分片，不自动提供 Docker 环境。

```bash
cargo xtask ci test --group starry-apps --list
cargo xtask ci test --group axvisor-nightly --list
cargo xtask ci test --group benchmarks --list
cargo xtask ci test --manifest common/regression.toml
```

### 添加测例

在 `test-suit/`、`apps/` 和 `benchmarks/` 的系统子目录中按执行环境选择文件。需要模拟器的检查放入 `qemu.toml`，实体板放入 `boards.toml`，仅在构建容器中运行的检查放入 `host.toml`。复合命令按所需环境整体归类。例如 [AxVisor 定时器压力测试](checks/apps/axvisor/qemu.toml) 和 [StarryOS 性能测试](checks/benchmarks/starry/qemu.toml) 都使用 QEMU。NixOS 专用镜像检查单独放在 `apps/starry/nixos.toml`，性能测试的宿主机检查放在 `tests/benchmarks/<系统>/host.toml`。每条 `[[check]]` 只需要填写 `command`。例如在 `scripts/jenkins/checks/test-suit/starryos/qemu.toml` 中添加一个 QEMU 用例时，可使用下面的格式，将占位符替换成实际用例名。

```toml
[[check]]
command = "cargo xtask starry test qemu --arch riscv64 --test-case <用例名>"
```

长期维护的检查建议显式填写 `id` 和 `name`。公共检查用简短的项目名，模拟器检查的 ID 用 `qemu` 标明环境，实板检查用 `board`，例如 `starry-board-sg2002`。ID 只使用小写字母、数字和连字符。标题以 `Board` 或 `QEMU` 开头，省略所属任务名，例如 [ArceOS CPU 检查](checks/test-suit/arceos/qemu.toml) 使用 `arceos-qemu-cpu-x86-64` 和 `QEMU x86_64 · CPU`。手动填写 `CHECK_ID` 时使用待测提交中的 ID，历史构建的归档沿用当时的 ID。

文件位置决定所属任务和执行环境，板测清单自动选择板测节点。命令未指定 ID 时，计划生成器用目录、文件名、命令摘要生成稳定 ID，调整清单顺序不会改变它。相同清单中需要重复执行相同命令时请分别设置不同的 `id`。普通检查按命令退出码生成一项 JUnit 结果，常规板测按测试组记录。多行脚本使用 TOML 多行字符串。

需要 LVZ 专用镜像时指定 `image = "lvz"`。可选字段还包括 `name`、`timeout_minutes` 和 `incremental_command`。如需精确限定增量范围，可配置 `impact_targets`、`impact_packages`、`impact_paths` 和 `suite`。独立性能命令默认直接执行，需要复用预编译工具或解析性能指标时再设置 `phase` 或 `performance_report`。

[增量筛选](planning/changes.py) 只在 PR 和有基准提交的非主干分支推送时启动，复用仓库的包依赖分析和测试用例发现函数。[命令解析](planning/routing.py) 可识别单行 `cargo xtask <系统> test board` 和 `test qemu`，从静态参数和板卡构建配置提取板型、架构、用例或测试组。显式筛选配置优先。板测示例如下。

```toml
[[check]]
command = 'cargo xtask axvisor test board --board asus-nuc15crh --test-case linux --server "$OSTOOL_SERVER"'
```

板测命令支持直接调用 Cargo，也支持在前面加 `KEY=value` 或 `env KEY=value`。[命令解析器](planning/cargo_command.py)也能识别 `cargo +nightly --quiet xtask` 等带工具链或全局参数的命令。板型须写成明确的名称，便于维护任务提前核对。主 CI 的每个板测检查只执行一次 `cargo xtask … test board`，确保一份事件日志对应一次测试。可以在同一检查中先拉取镜像。StarryOS 和 ArceOS 每次指定一个板型，多个板型分开写成多个 `[[check]]`。AxVisor 支持在一次命令中用逗号分隔多个板型。

日常增量计划会跳过仅供夜间任务使用的应用和性能套件，仍按路径运行 `ci-config`、qperf 等相关检查。日常测试依赖的应用输入（例如 `apps/starry/ivshmem`）仍会触发对应的系统测试。三个夜间任务始终选择全部已启用的检查。

仅修改 ASUS 的板测配置时，计划只选中这条命令。修改 Jenkins 清单本身会触发整个主任务。涉及多个系统时合并各自的筛选结果。系统已知但测例无法匹配时扩大到该系统，变更范围未知或依赖分析失败时执行完整主任务。动态命令和跨系统依赖可能无法准确推导，建议显式声明其范围并启用每日全量回归。

按套件选择用例时，只有能够完整解析且与 `suite` 一致的单条 QEMU 命令才会缩小到具体用例。板测、复合脚本和含额外参数的命令按原检查执行一次。例如改动 StarryOS AArch64 的共享构建配置会同时运行普通 QEMU 测试和内核测试，改动 ArceOS RISC-V 的 `task-ipi` 配置也会保留绑定宿主 CPU 的专项测试。

[增量筛选](planning/changes.py) 会保留当前计划内 `impact_paths` 直接命中的检查。它不会跨目录把夜间检查加入主 CI。[Workspace](checks/workspace/tools.toml) 保留 qperf 宿主机回归。[linux-perf 下载恢复检查](checks/apps/starry/host.toml) 仅随 Starry Apps 定时运行，手动开启 `RUN_CLIPPY_ALL` 只额外选择完整 Clippy。

对 `suite` 中登记的 `ktest-qemu` 和 `ktest-board`，只要声明的软件包受影响，或变更位于声明的配置目录内，计划就会保留该检查的完整命令。例如修改 `axvm-kernel-tests` 的 `loongarch_iocsr.rs`，计划会选中 [AxVisor 清单](checks/test-suit/axvisor/qemu.toml)里的 `axvisor-qemu-loongarch64`，沿用 LVZ 镜像。

Agent 缺少 Cargo 时，[计划脚本](planning/plan.py) 在本机缓存的标准容器中读取 Cargo 元数据。节点需能检出基准提交。

### 板型与运行环境

当前主任务在 [StarryOS](checks/test-suit/starryos/boards.toml) 上测试 SG2002、VisionFive2 和 BananaPi K3，在 [AxVisor](checks/test-suit/axvisor/boards.toml) 上测试 ASUS NUC15CRH 和天虹 MiniPC D3 的 Linux 客户机。飞腾派仍暂停。[节点巡检](runtime/health.py) 从启用的检查推导所需板型。

常规系统板测放在 `boards.toml` 中。计划阶段会核对板测标记和命令，写在普通 QEMU 清单里的板测命令会报错。为每条板测命令显式填写 `--server "$OSTOOL_SERVER"`。Docker 传入 Jenkins 全局变量，由容器内的 Shell 展开。增量计划按板测条目执行，多个变更命中同一条目时只运行一次。现有清单保留固定 ID 和可选的手动快捷选项 `scope`。新测例可以通过子任务的 `CHECK_ID` 单独运行，无需增加菜单选项。未接入的板型保留为注释。

[K3 启动检查](../../tests/system/starry/board/bananapi-k3/boot/board-bananapi-k3.toml)通过 OSTool Server 获取该板卡绑定的设备树。Jenkins 在同一个工作区先执行 `cargo xtask image pull` 准备通用 RISC-V BusyBox 镜像，再执行板测。镜像准备失败时不会申请板卡。宿主机无需分发设备树和根文件系统。详见 [K3 启动说明](../../.agents/skills/arch-platform-porting/references/boot-debugging.md#starryos-原生启动)。

ArceOS、StarryOS 和 AxVisor 的常规板测每条 `[[check]]` 运行一次 `cargo xtask … test board`，一次可以包含多个测试组。子任务在 `target/jenkins/checks/<检查 ID>/` 归档 `events.jsonl`、`report.xml` 和 `test.log`。[报告脚本](reports/junit.py)要求命令成功、事件完整、至少一组通过且没有失败组。事件中的板型必须与命令指定的板型一致。StarryOS 显式选择测例时，报告还会核对测例集合。部分组因缺少环境变量跳过时，JUnit 保留跳过标记。全部跳过时该检查失败，即使命令返回 0。JUnit 保留每组的跳过记录，另记一条执行失败。

单组板测失败时，如果日志末尾有内核记录的同步致命信号，JUnit 和构建摘要会标明 `SIGILL`、`SIGSEGV`、`SIGBUS` 或 `SIGFPE`。多组共用一份日志时只报告各组的事件结果，避免把其他组的信号记在失败组上。

PR 切换目标分支时根据新基线重新选测。只编辑标题或描述不会派发测试，也不会取消当前构建。

总检查失败时，先看 **Failed checks**。点击测例名跳到同一提交、同一轮的单项 Check。取消项单独折叠。重跑后，**Outstanding checks** 列出仍未通过的项目，未启动的项目没有链接。GitHub 暂时无法列出检查时仍可使用各阶段控制台。

Rust 编译或 Clippy 报错时，单项 Check 的 **Failure details** 最多展示 12 个指向受测提交的源码行链接。每次单项重跑都生成新的检查摘要。为避免旧错误残留，不再向 Files changed 追加标注。总检查单独列出整体结论、未通过项和最近一次重跑的测例及其控制台链接。

GitHub Checks 在单项检查中直接展示失败和超时原因。展开 **Build log** 可查看最多 50 行经过筛选的事件，行号对应原始 test.log。内容较长时保留前后各 25 行。成功时直接展示已有的测试统计和分段耗时，更多数据见 **Metrics**。可识别的 Rust 报错会附上错误码或断言类型，源码链接指向受测提交。StarryOS 系统测试会列出失败子用例、退出状态和耗时。AxVisor QEMU 失败时，报告根据 axbuild 的汇总列出通过数和最多 16 条子测例结果，优先保留失败项。只有运行器明确报告匹配到失败标记时才展示该标记，避免把客户机回显的命令当成错误。

公开日志保留 `test.log` 行号，统计 WARN、ERROR、CRITICAL 和 PANIC。每处错误取前 10 行、后 20 行，合并相邻或重叠的片段，最多展示 3 段、120 行。没有定位到错误时回看最近 30 条可公开记录。超长单行只解析首尾各 4096 个字符，仍按一行计数。只显示已识别字段，省略的行会造成行号跳跃。多项失败时按页面容量缩短片段。性能统计与已通过的包名折叠在表格下方。比如加载客户机资源失败时，摘要会提示找不到启动资源，内核 panic 和控制台清理告警保留在详情里。未提取到可公开的错误时显示 `cause unconfirmed`，可在 Jenkins 打开对应检查的 `test.log` 核对原文。诊断内容不参与通过判定或重跑选测。

[执行脚本](runtime/run_check.py)通过 [Docker 入口](runtime/docker_run.py)运行矩阵任务，测试容器统一映射 `/dev/kvm`。计划、检查、结果汇总和维护入口都限定在节点清单内的八个 Linux Agent。新增节点时同步更新 [节点清单](planning/layout.py) 以及两份 Groovy 入口的 `agentPool`，部署一致性测试会检查它们。已有 `kvm` 标签可以保留。所有候选节点都需要允许 Docker 映射该设备，否则普通任务也可能启动失败。VMX 测例还要求支持嵌套虚拟化。

未接入或暂停的板测在各目录的 `boards.toml` 中保留为注释。日常板测放在 `test-suit`，夜间功能测试放在 `apps`，板上性能测试放在 `benchmarks`，例如 [ArceOS 组件加载与调用](checks/benchmarks/arceos/boards.toml)。确认板型、资源和启动配置后，取消对应 `[[check]]` 及其 `[[check.suite]]` 整段的注释。

日常 CI 中，[Workspace](checks/workspace/host.toml) 负责 Task Switch 转换测试和 Block RW 板测封装检查，[ArceOS](checks/test-suit/arceos/host.toml) 负责组件加载器和模块测试。四项检查沿用 GitHub `benchmark-host-checks` 的触发范围。全量检查或改动涉及 `tools/axbuild`、`tests/benchmarks` 时执行。GitHub 日常矩阵已移除同名组合检查。

只有 StarryOS 性能测例需要 tg-xtask 时，Jenkins 才构建一次并分发到各个工作区。这些测例只等待 Build xtask 成功。当前未启用依赖 OrangePi 的性能测例。

[StarryOS 性能清单](checks/benchmarks/starry/qemu.toml)用 `performance_report` 指定预期指标。例如 `performance_report = "block-io"` 要求日志至少能解析出一项 `block-io/` 指标。只有其他测例的指标时，检查会失败且不生成性能报告。ArceOS 的运行时内存检查用 `performance_report = true` 启用通用报告解析。

[StarryOS 应用清单](checks/apps/starry/nixos.toml)中的 `nixos-qemu-x86-64` 使用专用配置 `image = "nix"`，`command` 只写容器内的命令。[launch_nix()](runtime/docker_run.py) 将工作区挂载到 `/workspace`，沿用 Nix 镜像的工具链，取消时与普通测试共用 [managed_run()](runtime/docker_run.py)。该测例只允许受信任的 StarryOS 应用任务执行。每台宿主机应在 Jenkins 使用的 Docker 上下文中提前执行 `docker pull docker.io/nixos/nix:2.33.1`。缺少镜像时巡检会告警，测例启动会失败。单独运行时在 `tgoskits-starry-apps` 中填写 `APPS=nixos`，架构留空或指定 `x86_64`。

手动填写 `APPS` 时使用相对于 `apps/starry/` 的应用根目录。Jenkins 遇到应用根目录就停止向下查找，例如可以填写 `linux-perf`，填写 `linux-perf/rust` 会在生成计划时被拒绝。通用模板不声明额外运行能力。应用的 `requires` 列出能力时，计划会提示缺少的能力，例如 `venus-regression` 需要 `virgl`。NixOS 仍由带 `--cap nix` 的专用模板执行。

`nixos-qemu-x86-64` 必须在清单中声明 `image = "nix"`，由 Jenkins 负责容器启动和回收。

### 夜间性能数据发布

开启 `TGOSKITS_SCHEDULES=true` 并刷新任务后，Jenkins 每天北京时间 05:40 执行全部已启用的性能测例。ArceOS 运行时内存独立执行，StarryOS 的 6 项测量共用一次工具构建。应用压力测试由 02:00 的 Starry Apps 执行，`apps/.ignore` 排除了 stress 目录，因此四个架构各有独立命令。

[Docs Pages](../../.github/workflows/docs.yml) 每天北京时间 06:15 运行 `reports`，使用日常桥接的 Jenkins 凭据查找当日 05:40 起的定时构建。未查到本轮构建时，尝试读取 Benchmark 任务的定时器配置。确认定时器已关闭就直接沿用历史。定时器开启或配置读取返回 HTTP 403 时，每 30 秒重查，最多等待 30 分钟。定时发布等满 30 分钟仍未找到本轮构建时，工作流会提示本次未更新性能数据，继续发布文档并沿用历史。若构建仍在运行，任务会等待完成。只有构建成功、归档编号和提交有效、各项指标齐全时，才生成 `benchmark-updates`。同一次运行的 `build` 按构建开始的 UTC 日期和提交更新历史，同日同提交重复发布会覆盖相应数据点。

GitHub 定时工作流在默认分支运行。手动运行 Docs Pages 时，`benchmark_build` 留空只发布文档，填 `latest` 读取最近的定时构建，填编号可补发指定的 Jenkins 定时构建。只有本仓库的 `main`、`dev` 和 `jenkins-test` 分支可读取 Jenkins。手动运行会尝试发布所选分支的站点，单纯验证时请直接查看 Jenkins 归档。

## 在 Jenkins 中统一配置板测服务

在 Jenkins 的 **Manage Jenkins → System → Global properties** 中勾选 **Environment variables**，添加下表中的变量并保存。非默认端口直接写进 URL。示例域名需替换为实际地址。

| 名称 | 示例值 | 用途 |
|---|---|---|
| `OSTOOL_SERVER` | `https://board.example.invalid:8081` | 必填，认证模式要求 HTTPS |

节点或任务中的同名变量可能覆盖全局值。全局变量仅填写地址，不要填入令牌。[执行脚本](runtime/run_check.py) 检查变量并对日志中的服务地址脱敏。请限制节点、进程参数和日志的访问权限。

### 手动运行

进入 Common 下的 `tgoskits-ci`，选择 Build with Parameters。在 `CI_REF` 填入分支名即可。默认使用 GitHub 和 `ci` 范围，需要时调整 `CI_SOURCE` 和 `TEST_SCOPE`。构建启动后即锁定提交，分支后续更新不会改变已生成的计划。GitHub Actions 的 `scope` 使用相同选项，所有请求都发送给主任务。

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
python3 scripts/jenkins/planning/matrix.py main
TEST_SCOPE=sg2002 python3 scripts/jenkins/planning/matrix.py main
```

### 在 GitHub 重跑失败项

从当前提交的 **Checks** 打开最新记录。修改 [bootstrap.groovy](pipelines/bootstrap.groovy) 后，需要用已发布的代码更新共享任务。点击按钮前确认已按[派发指南](github/webhook.md)在 GitHub App 订阅 Check run。仓库有写权限的成员可以选择以下操作。

| 入口 | 执行范围 |
| --- | --- |
| 单项 **Re-run** | 只执行该项，包括已通过的测例 |
| **Jenkins / CI** → **Re-run failed jobs** | 在原计划内补跑失败、取消和未执行的测例 |
| **Jenkins / CI** → **Re-run all jobs** | 固定原提交重新生成计划，不继承上一轮结果 |
| 手动 Actions 运行的 **Jenkins / On demand** | 单独重跑该作业会复用原计划，重新选测使用 **Re-run all jobs** |

批量操作要等最新的 **Jenkins / CI** 结束后才会显示。单项重跑期间，总检查会重新进入运行状态。[补测处理器](github/check_replay.py)保留有依据的成功结果。若 Preflight 阻塞下游，补测会在预检通过后继续执行原计划中的缺失项。流水线失败且没有可补测的项目时，使用 **Re-run all jobs**。旧链接仍指向历史结果。

主任务保留最近 30 次构建的归档，子任务保留最近 10 次，构建历史上限为 14 天。原始构建和归档已清理时，使用 **Run workflow** 发起新的手动运行。若总检查超过 10 分钟没有更新，先核对 Jenkins 主构建和单项重跑是否仍在执行。

### 按原计划重跑一项检查

增量检查的 `suite-...` ID 由原构建生成。要单独重跑，在对应的 Jenkins 子任务中打开 **Build with Parameters**，填写以下两项，其他参数保留默认值。

| 参数 | 填写内容 |
|---|---|
| `PARENT_BUILD` | 原 `tgoskits-ci` 主构建编号，勿填子任务编号 |
| `CHECK_ID` | 原计划中该阶段的完整检查 ID，例如 `suite-starry-qemu-aarch64-qemu-pid1` |

重跑时无需填写分支或提交号。流水线先读取原主构建的 `target/jenkins/report/matrix.json`，核对主构建编号、阶段和检查 ID，再按归档中的 `identity.PLAN_SHA` 检出源码。归档缺失、阶段不符或找不到该项时停止。

流水线从原主构建恢复控制脚本、计划和触发类型。原 PR 仍使用隔离缓存。填写 `CHECK_ID` 时只执行指定检查，不补跑关联检查。只填 `PARENT_BUILD` 时会重跑原计划中该阶段的全部检查。在 Jenkins 页面手动重跑不会回写 GitHub Checks。在 GitHub 单项 Check 中发起的重跑由派发器回写结果。归档过期、提交不符或当前阶段找不到该 ID 时，重跑失败。若需要按当前清单运行完整架构套件，留空 `PARENT_BUILD` 并使用固定 ID，例如 `starry-qemu-aarch64`。

## AtomGit 分支轮询

Jenkins 直接读取 [AtomGit 仓库](https://gitcode.com/rcore-os/tgoskits) 的部署分支。只对受信任、限制写入的分支启用，构建会执行该分支上的代码。轮询、派发、主任务和五个子任务均从 AtomGit 加载脚本和测试源码。外部依赖、固件和容器镜像仍沿用项目配置。

1. 确认两个仓库的目标分支已同步到同一版本。先运行 `python3 scripts/jenkins/deploy.py --deploy` 升级现有日常任务。然后在 Jenkins 全局环境变量中设置 `TGOSKITS_ATOMGIT_POLL=true`。
2. 在部署终端设置同名变量，再运行部署脚本。`--atomgit` 只管理 System 文件夹内的轮询和派发任务，复用现有节点和宿主机维护服务，不重复注册夜间任务。省略该参数时只管理原有任务。

   ```bash
   export TGOSKITS_ATOMGIT_POLL=true
   python3 scripts/jenkins/deploy.py --atomgit --plan
   python3 scripts/jenkins/deploy.py --atomgit --deploy
   python3 scripts/jenkins/deploy.py --atomgit --check
   ```

3. 在 `TGOSKits/System` 查看轮询记录，在 `TGOSKits/Common/tgoskits-ci` 查看构建参数和结果。关闭时把两处变量设为 `false` 并重新部署，移除定时器。

`tgoskits-atomgit-poll` 每两分钟读取分支最新 SHA，一次只处理最新提交。SHA 未变时跳过。不查询 GitHub 分支，同一提交推到两端时可分别触发。读取失败或派发未能启动主任务时，下轮重新检查最新提交。派发任务在主任务启动后才回报 `started:<SHA>`，轮询收到确认后记录该提交。测试结果在 `tgoskits-atomgit-dispatch` 及其下游 `tgoskits-ci` 查看。

派发任务等待主任务结束，新派发会中断上次派发及其等待中的构建。首次运行使用全量，后续按最近成功的 AtomGit 派发 SHA 计算累计差异，基线不可用或历史分叉时回退全量。测试失败不会每两分钟重跑。手动重试可在派发任务的 `CI_REF` 填写分支上的完整提交号，这也会中断正在运行的派发。当前只轮询分支，不监听合并请求或回写 AtomGit 状态。

## GitHub Actions 与 Jenkins

[派发器](github/dispatch.py)直接接收仓库事件。[GitHub 工作流](../../.github/workflows/jenkins-ci.yml)保留手动运行、镜像发布和外部 PR 检查。

### 连接配置

先按[共享 Webhook 配置](github/webhook.md#2-部署与验证)部署派发器并设置订阅。`JENKINS_APP_SLUG` 在 Jenkins 和 GitHub Actions 中应一致。`TGOSKITS_GITHUB_APP` 指向 Jenkins 内的 GitHub App 凭据，私钥只保存在 Jenkins。

仓库变量 `JENKINS_WEBHOOK=true` 让手动任务也经派发器提交。若手动任务使用 HTTPS 直连，需为 GitHub 配置 `JENKINS_USER` 和 `JENKINS_API_TOKEN`，对应账号需要查看队列、触发和取消主任务、读取构建及计划的权限。读取性能归档的工作流仍需相应的只读权限。

日常结果由指定 App 的 `Jenkins / CI` 提供。外部 PR 和未接入的分支不产生此检查，设置合并规则时应区分来源。

### 查看结果和取消

- GitHub Checks 的 **Details** 和摘要首行的 **Console Output** 直接打开 Jenkins 控制台。总检查指向主任务，表格提供各子任务的控制台链接。单项检查指向所属子任务。**Logs** 直接打开本测例的 Jenkins 执行步骤，无法唯一定位时隐藏该链接。单项重跑开始后切换到新构建的独立控制台。已有归档时提供该项的 `test.log` 链接，缺少归档时请查看 **Console Output**。归档过期后可在构建保留期内查看控制台。
- 公开链接只使用 [Jenkins 公网域名](https://jenkins.rcoreos.com/)，查看日志仍需相应 Jenkins 权限。任务路径或构建编号不符合预期时，**Details** 回到该提交的 GitHub Checks。可在仓库根目录用 `groovy scripts/jenkins/tests/check_links.groovy` 离线核对链接和补测记录。
- 打开 PR 的 Checks，或在 Commits 点击提交旁的状态图标。日常 CI 在 Jenkins App 下显示总检查及实际启动的 Preflight、Workspace、ArceOS、StarryOS、AxVisor 各项检查，例如 `Workspace / std-tests`。手动限定范围使用单独的检查名。
- 日常测试由 Jenkins 独立执行。要主动取消，请在 Jenkins 停止对应的主构建。PR 关闭、改目标或替换头提交时，[主流水线](pipelines/pipeline.groovy)会取消独立 PR 的过期测试。与推送共用的构建只跟踪分支头。
- 手动 Actions 运行会核对本轮选测计划。交接前取消时，脚本核实队列或构建身份后请求停止。交接后 Jenkins 只在确认对应手动运行已取消时停止。
- 本地同步运行桥接脚本时不加 `--handoff`，脚本等待最终结果并[对照计划核验 JUnit](reports/build_report.py)。可用 `python3 scripts/jenkins/tests/test_github_bridge.py -v` 验证模拟交接、同步等待和取消。
