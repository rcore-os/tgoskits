---
sidebar_position: 7
sidebar_label: "基准验证"
---

# 性能基准验证

Jenkins 运行性能测量，GitHub 读取成功构建的报告并更新文档。定时测量不按提交差异筛选。

## 1. 所有者与调度

任务 `tgoskits-benchmarks` 使用 `scripts/jenkins/checks/benchmarks/`。所有当前启用的检查均可通过 `cargo xtask ci test --group benchmarks --list` 查看。

### 1.1 日常工具回归

Jenkins 在 `scripts/jenkins/checks/workspace/host.toml` 和 `scripts/jenkins/checks/test-suit/arceos/host.toml` 登记四项宿主机检查。全量运行或改动涉及 `tools/axbuild/`、`tests/benchmarks/` 时执行。

- 在 AArch64 上交叉测试 `task-switch` 的数据转换。
- 检查 `block-rw-bench/rust` 的格式，运行 Clippy 和 `board_profiles` 测试。
- 关闭默认功能，运行 `arceos-component-bench` 装载器库测试。
- 显式指定 `tests/benchmarks/arceos/component-bench/module/Cargo.toml`，测试独立工作区的所有二进制目标。

四项检查分别报告结果。宿主机检查不占用实体板卡，也不向性能矩阵提供构建产物。

### 1.2 基准调度

开启 Jenkins 定时任务后，每天北京时间 05:40 启动性能任务。手动执行只验证所选提交，不会发布到历史。

## 2. 清单与矩阵

`scripts/jenkins/pipelines/performance/benchmarks.groovy` 将独立基准与需要共同构建工具的基准分开调度。

### 2.1 矩阵分组

ArceOS 的内存对照独立执行。StarryOS 先准备工具，再执行六项 QEMU 基准。OrangePi 的九项板测仍是注释模板，启用前需核对设备与下列资产。

AxVisor 板卡性能用例位于 `tests/benchmarks/axvisor`；`board_test_group_roots()` 将该目录纳入默认 `.` 组，因此 `--board` 和 `--test-case` 仍通过原入口选择用例。`vm_configs` 是宿主 initramfs 的打包输入，客户机启动资源由 `prepare_guest_payload()` 放到 `/guest/builtin`，不再嵌入宿主内核。无宿主块设备的 VCPU 用例直接保留内存根。

运行 Orange Pi 5 Plus 的 `ivshmem-benchmark` 测例前，部署方将同批 Linux `Image`、`ivshmem.ko`、`ivshmem-linux-bench` 与 Zephyr 镜像、DTB 从 tgosimages `orangepi.tar.xz` 安装到板端持久根分区 `/guest/ivshmem/benchmark/`。Linux 逐轮发出整块载荷，Zephyr 读完后原样回传，Linux 校验全部字节。`ci_perf_report.py` 将 Linux 发送与接收的速率写入 `ivshmem-roundtrip/` 序列。Linux 从 SD 卡根分区 `/dev/mmcblk0p2` 启动，DTB 由 AxVisor 生成。 [板卡基准与镜像准备](https://github.com/rcore-os/tgoskits/tree/dev/tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark)

Orange Pi 5 Plus 的 IVSHMEM 模板在同一项检查中依次选择 `ivshmem-benchmark` 和 `ivshmem-latency`，上限为 135 分钟。两个用例分别申请会话，可能分配到不同的实体板。手动运行 `cargo xtask benchmark --os axvisor --test ivshmem` 时会选择相同的两项测试。Jenkins 通过 `--server` 显式指定板测平台。

`ivshmem-latency` 在 Linux 和 Zephyr 之间发送 48 字节的往返探针。按[板卡基准与镜像准备](https://github.com/rcore-os/tgoskits/tree/dev/tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-latency)安装 `/guest/ivshmem/latency/` 下的程序和镜像。两端调用 `ivshmem_set_notify` 关闭门铃，仅轮询共享内存。报告只发布有效且一致的 `notify=poll` 样本。缺少这类样本或结果冲突时，检查失败，Jenkins 保留 Markdown 诊断明细。

延迟指标 `ivshmem-latency/roundtrip/*` 以微秒发布，保留三位小数。历史页面只将这六项旧记录的纳秒值除以 1000，再按名称合并。带宽指标的名称和单位保持不变。

OrangePi 网络吞吐检查选择 `benchmark/network-throughput` 并显式传入 `--board-config board-orangepi-5-plus.toml`，避免应用同时提供 OrangePi 与 AKA 配置时无法确定配置文件。`tests/benchmarks/starry/network-throughput/network-bench.sh` 使用 ostool-server 专用 3000 端口的 HTTP 上传、下载和终态查询接口；每条流只有在 `completed` 且客户端与服务端字节数一致时才计入结果。`STARRY_NETWORK_BENCH_RESULT` 经报告器保存为 `network-throughput/<case>/<direction>`，与原 iperf3 指标分别保留历史。

### 2.2 StarryOS 与 Linux 配对

每项 QEMU 基准先运行 `cargo xtask benchmark --os linux --test <名称>`，再用同一名称运行 `cargo xtask benchmark --os starry --test <名称>`。Jenkins 复用预先构建的 `tg-xtask`。两端使用相同配置和独立的根文件系统副本。报告按检查 ID 核对两段日志的工作负载和指标，缺少任一端就判定失败。

### 2.3 ArceOS 运行时内存

`arceos-performance-runtime-memory-aarch64` 在 Jenkins 标准镜像中执行 `cargo xtask benchmark --os arceos --test runtime-memory`。清单中的 `arceos-benchmark-qemu` suite 指定 `arch = "aarch64"` 和 `cases = ["runtime-memory"]`。脚本在相同的 QEMU 配置下分别运行 Linux 和 ArceOS 上的同一份常驻负载，读取宿主 QEMU 进程的 `Pss`，不是直接测量内核占用。

正式测量对每端取 5 轮稳态 PSS 均值的中位数。`run.py` 用未舍入的数值判断 ArceOS 相对 Linux 的降幅是否至少为 15%。只有正式通过后，脚本才输出 `ARCEOS_RUNTIME_MEMORY_RESULT`，由 `ci_perf_report.py` 提取三项指标。失败或本地 `--smoke` 自检不产生可发布的测量结果。

| 历史指标 | 含义 | 单位 | 趋势方向 |
| --- | --- | --- | --- |
| `runtime-memory/pss/linux` | Linux 端稳态 PSS | MiB | 越低越好 |
| `runtime-memory/pss/arceos` | ArceOS 端稳态 PSS | MiB | 越低越好 |
| `runtime-memory/reduction` | `100 × (Linux PSS − ArceOS PSS) / Linux PSS` | % | 越高越好 |

看板的 `source=arceos` 页面在“内存”分类下展示三条独立趋势。降幅本身比较的是同一次测量的两个系统，而看板告警比较的是每一项指标与其自身的历史基线；告警阈值不会替代正式测量的通过条件。

### 2.4 数据流

`run_check.py` 把输出保存为 `performance.log`，再调用 `tools/ci/ci_perf_report.py` 解析指标。控制台日志、Markdown 报告和 `performance.json` 归档在每项检查的目录下。

## 3. 报告与历史

发布任务只读取 Jenkins，不触发测试。

### 3.1 汇总结果

`docs.yml` 的 `reports` 任务每天北京时间 06:15 查找当日 05:40 起的 Jenkins 定时构建，最多等待 30 分钟让任务出队。若构建正在运行则等待。失败、编号不匹配、缺少报告或指标为空都会阻止本次发布。手动运行 Docs Pages 时，`benchmark_build` 填 `latest` 或指定定时构建编号即可补发，留空只发布文档。

### 3.2 历史发布

`scripts/jenkins/github/benchmark_docs.py` 的 `export()` 根据本次矩阵中的 `performance_source` 分组，生成 `benchmark-updates`。同一工作流的 `build` 任务下载该归档，将本次 GitHub 运行编号、待测 SHA 和构建开始的 UTC 日期传入 `ci_perf_pages.py`。脚本保留没有新数据的来源，按日期和提交替换重复记录。未接入的板卡仍可查看历史值。

### 3.3 展示页面

`https://rcore-os.cn/tgoskits/benchmark` 是 Docusaurus 站点里的一个页面（`docs/src/pages/benchmark/index.js`），在浏览器里读取同目录的 `benchmark/history.json`，所以数据更新不需要改动页面代码。`docs/plugins/benchmark` 在构建后把页面同时发布到 `benchmark/index.html`，旧的目录地址 `/tgoskits/benchmark/` 也是同一份页面。

默认视图是跨来源的性能总览：每个来源一张卡片（最近一次构建、综合变化、状态计数），以及一张汇总全部用例的表格（指标数、综合变化、状态计数和近期趋势），按 `history.js` 的 `SOURCE_TITLES` 顺序分组。点击用例进入对应来源并只显示该用例。页面左侧固定一条层级树导航：第一级是总览、告警和各数据源（数据源随 `history.json` 自动出现，带构建次数）；点击某个数据源切换到它并紧接着展开它的分类（第二级），点击某个分类把内容筛选到该分类（URL 参数 `cat`）并紧接着展开它下面的用例（第三级），点击用例选中它并滚动到该用例区块，再点一次取消选中。整行可点击，带展开箭头（▸/▾），每级缩进 16px，不画连线，选中项高亮，默认展开当前所在路径；父节点带 `aria-expanded`，选中项带 `aria-current`，整棵树可用 Tab、Enter 和空格操作。点击已展开的数据源只折叠它、不取消选中；再次点击已选中的分类只折叠或展开它的用例。当前构建没有数据的分类不列出，已选中的分类始终保留并标注「该构建无数据」；当前构建未测量的用例默认不列出，勾选“包含当前构建未测量的历史指标”后才会出现。侧栏高度固定为视口高度减去导航栏高度并在内部滚动，右边框画在侧栏自身，因此页面内容很短时边框也通到窗口底部。顶部控制条只保留当前构建、趋势范围和视图。窄屏下导航栏收起成一个按钮，点开以抽屉形式显示。地址不带 `source` 参数时是总览，带 `source=axvisor` 之类的参数时直接进入该来源，带 `page=alerts` 时进入告警页。

告警页与总览、数据源并列，列出各来源中相对基线变化超过 5% 的指标：劣化超过 10% 为退化，劣化超过 5% 为关注，改善超过 5% 为改善，先按严重程度再按变化幅度排序。默认只显示全局最新构建日期当天的告警，并在页面上标明该日期；可以用时间范围快捷切换（最新一次构建、近 7 天、近 30 天、全部历史）或日期选择器查看历史，结果按构建日期倒序分组，每组可折叠，默认只展开最新一组。每条告警给出严重级别、数据源、用例、分组与指标名、当前值与基线值、带方向箭头的变化幅度、构建日期与序号以及链接到提交的修订短哈希；点击就地展开该指标最近 10 次构建的数值与基线、迷你趋势和「查看图表」按钮，点它切换到对应数据源、选中该用例并滚动到对应图表，找不到图表时落到用例区块。页面顶部按严重级别和数据源给出计数汇总，没有告警时显示空状态文案。数据层是 `docs/src/lib/benchmark/alerts.js` 的纯函数，页面用 `useMemo` 按所选范围计算一次，不在每次渲染时重算。

页面把指标名当作路径：首段是用例，末段是曲线，中间各段与单位确定分组。例如 `runtime-memory/pss/linux` 和 `runtime-memory/pss/arceos` 同属 `pss` 分组，但分别绘图。用例标题、分类和源码目录在 `docs/src/lib/benchmark/catalog.js` 维护；`docs/plugins/benchmark` 在构建时读取 `scripts/jenkins/checks/benchmarks/`，提供每个用例对应的 check 与运行环境，`yarn test` 会校验目录、清单和仓库目录三者一致。未登记的用例仍会显示，只是没有标题和溯源信息。

对比规则：每条折线的基线是它在当前构建之前的最近 10 个有效数据点（不含当前这次）去掉一个最大值和一个最小值后的平均；有效点不足 10 个就有几个算几个，只有 1~2 个时不去极值直接求平均，没有有效点则没有基线；当前构建之前没有有效数据点的指标标为「新增」，不计入综合变化。相对基线劣化超过 10% 标为退化、超过 5% 标为关注，改善超过 5% 标为改善，其余视为持平。图上每条折线各画一条同色虚线基线，劣于基线的数据点标红。当前构建没有测量的指标默认隐藏，勾选“包含当前构建未测量的历史指标”后显示。

拆图规则：一个指标一张图。同一路径与单位下只要有不止一条折线，就每条折线单独成一张图，标题为「原分组标题 · 折线标题」，分组 id 为「指标路径 + 单位 + 折线标签」，便于以后把同一参数的不同系统放进同一张图；只有一条折线的分组保持原有 id 与标题。唯一的例外是同一负载的重复采样轮次，它们聚合成一条均值线加最小–最大带，由 `docs/src/lib/benchmark/catalog.js` 用例定义里的 `aggregate` 标记，目前只有正式 `task-switch-pmu/avg_cycles/index-0..29` 的 30 轮重复采样，旧 GPIO 序列不并入该聚合。组件不硬编码用例 id。用例定义里标记 `disabled` 的用例（目前是 tennis-yolo，CI check 已停用）不进入归一化后的数据，源页面、总览看板和 CSV 导出都不显示它。

单位换算：页面统一用标准单位显示，图表、表格、告警与 CSV 导出都用换算后的单位；换算表在 `catalog.js` 的 `UNIT_CONVERSIONS`。目前有三项：发布的速率 `MB/s` 换算成 `Gbps`（1 Gbps = 125 MB/s）；加速比 `x1000`（比值 ×1000）换算成比值本身 `×`；vCPU 负载的 `blocks/s` 换算成 `ops/s`（1 块 = 256 轮 × 3 次异或移位 = 768 次基本运算）。

若历史文件包含组件基准数据，页面分别绘制三项调用延迟（ns）和十五项动态加载耗时（μs，越低越好，包括 `ax-cpumask` 的三项）。仅将旧的 `component-bench/ax_sched_rr_dynamic_load_to_ready_median_ns`（单位 `ns`）在读取时除以 1000，并入 `component-bench/ax_sched_rr_dynamic_load_to_ready_median_us`。同一构建优先使用新记录；其余十四项不从旧数据推算，不展示模拟加载结果，也不换算调用延迟或其他纳秒指标。组件与运行时内存指标都写入 `arceos` 来源，并按各自用例分别展示。

跨系统对比：Starry/Linux 配对由同一次 check 中带 `linux/` 前缀的 Linux 指标和原始 Starry 指标并列生成，不写入手工常量。其他外部系统的固定参考值才画成横向实线（紫色，带数值标签和图例项），数值与来源写在 `catalog.js` 的 `COMPARISONS` 里；目前只有 rust-shyper 的任务调度与共享内存参考值。要新增外部参考，在 `COMPARISONS` 里加一条即可。

本地预览：在 `docs/` 执行 `yarn start`，并临时放一份 `history.json` 到 `docs/static/benchmark/`（不要提交）。
