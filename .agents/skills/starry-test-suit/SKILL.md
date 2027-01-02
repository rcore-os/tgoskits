---
name: starry-test-suit
description: 在本仓库中新增、重新分组、适配或验证 Starry 测试套件用例。处理 `tests/system/starry`、Starry 的 `qemu-*.toml` 或 `board-*.toml`、QEMU 构建包装目录、分组系统用例、成功或失败匹配规则、C、命令行、Python 或分组用例文件，以及 Starry 测试套件的持续集成或 `xtask` 行为时使用。
---

# Starry 测试套件

## 概述

Starry 测试由数据驱动。用例位于 `tests/system/starry`，发现与执行逻辑主要位于：

- `tools/axbuild/src/test/normal/starry/mod.rs`
- `tools/axbuild/src/execution/qemu/mod.rs`
- `tools/axbuild/src/execution/case/mod.rs`
- `tools/axbuild/src/execution/build/mod.rs`

QEMU 用例构建 `starry` 软件包，并运行对应体系结构的 `qemu-<arch>.toml`。板卡用例针对板卡目标构建 Starry，再通过板卡运行器执行 `board-<board>.toml`。

## 与其他测试层的边界

- 宿主 `std` 只验证算法、数据结构、状态机、协议解析和错误转换；不能用 fake runtime、fake IRQ、fake timer 或 shell prompt 代替 Starry 运行证据。
- ArceOS 的真实调度、IPI、IRQ、timer、SMP、affinity 和上下文切换优先放在 `tests/system/arceos/qemu/rust`，使用 `cargo xtask arceos test qemu ...`。
- Starry kernel 私有 Linux ABI、namespace、procfs、pipe、epoll 和内核生命周期语义保留在本 suite 或 Starry kernel axtest；Axvisor 和板卡专有行为分别使用 `cargo xtask ktest qemu`/`cargo xtask ktest board`。
- 同一 crate 可以同时有 std 模型测试和 QEMU/axtest 集成测试；按独立行为与故障种类去重，上层只补充低层无法证明的真实装配或运行时行为。不能用 host 编译、fake runtime 或 shell prompt 替代目标运行时证据。

用例的目标风险、必要性、缺陷敏感度与跨层去重先按
`test-quality` 判断；输入拒绝、错误传播和无副作用要求并入所属完整功能，不按每个参数或 errno 拆测。本技能只补充 Starry 测试套件的目录、发现、文件流水线和运行器契约，case 选择与 LTP 完成判定不因测试去重而削弱。

宿主 `std` 允许列表和 profile 规则见 `update-std-tests`，
ArceOS Rust QEMU 的发现与 runner 契约见 `arceos-test-adapter`。

## 工作流程

整套使用 `cargo xtask test qemu --os starry --arch riscv64` 或 `cargo xtask test board --os starry --board aka-00-sg2002`；用 `cargo xtask test check` 和 `--plan` 核对产品配置、变体和批次；CI 归属用 `cargo xtask ci check` 核对。单项用 `--case <ID>`。普通用例继承 `suite-policy.toml`，不在 CI 点名。下文旧入口仅用于原有筛选和专项参数。共享 DTB 用 `${workspace}/…`，普通相对路径以原配置为准，CLI 覆盖相对调用目录，不能按目录名前缀猜测。

1. 检查 `tests/system/starry` 下的目标目录，以及 `tools/axbuild/src/test/normal/starry/mod.rs` 中当前测试流程。
2. 判断用例运行于 QEMU 还是板卡，再选择根级用例或 `tests/system/starry` 下的构建包装目录。
3. QEMU 用例可以直接位于 `tests/system/starry/<case>` 并带匹配的 `build-*.toml`，也可以位于含相应构建配置的包装目录下。只为实际通过的体系结构添加 `qemu-<arch>.toml`。`qemu/standard` 包装目录根部保存构建配置，`system/` 是分组 QEMU 用例。
4. 客户机需要附加文件时，只能选择一种处理流水线：`c/`、`sh/`、`python/`，或使用子用例目录与 `test_commands` 的分组方式。
5. 板卡用例在用例目录中添加 `board-<board>.toml`，并确认本目录或最近的构建包装目录提供所需 `build-*.toml`。
6. 使用匹配的 `cargo xtask starry test ...` 命令验证。
7. 发现规则、持续集成预期或目录约定变化时，同步更新 `tests/system/starry/GUIDE.md` 和相关文档。

## 目录规则

- Starry 测试套件不再使用 `normal`、`stress` 等一级测试分组。QEMU 和板卡用例直接从 `tests/system/starry` 发现。
- QEMU 配置位于 `tests/system/starry/<case>/qemu-<arch>.toml`，或 `tests/system/starry/<build-wrapper>/<case>/qemu-<arch>.toml`。
- 板卡配置位于 `tests/system/starry/<case>/board-<board>.toml`，或 `tests/system/starry/<build-wrapper>/<case>/board-<board>.toml`。
- 在 `suite-policy.toml` 声明依赖的非空宿主环境变量名。`required_env = ["NAME"]` 缺失时阻塞；`optional_env = ["NAME"]` 缺失时仅跳过对应成员（例如 Wi-Fi）。发现和 `--list` 保留记录，不输出变量值；缺失时不得为该成员构建或占用板卡。
- 构建配置位于用例目录或最近的构建包装目录，命名为 `build-<target>.toml`；存在时也识别 `build-<arch>.toml`。
- 构建包装目录保存共享构建配置和多个用例。目录同时含 `build-*` 与 `qemu-*` 或 `board-*` 时，该目录本身也是用例。
- QEMU 发现先选择具有匹配体系结构或目标构建配置的目录，再在该目录及其下级目录中发现 `qemu-<arch>.toml`。
- 板卡发现扫描 `board-*.toml`，并从用例目录或最近的构建包装目录解析构建配置。
- 发现阶段解析得到的 `ConfigInput` 必须完整保留到请求准备阶段，不能只保留文件路径后再次读取；批次环境在发现前捕获，并由后续请求复用。构建配置缺少必需的 target 时，返回含源文件路径的普通错误，不能使用 `expect` 终止进程。相关入口为 `starry/test/board.rs` 与 `context/resolve.rs`。
- 批量 QEMU 运行跳过缺少所需 `qemu-<arch>.toml` 的目录。显式 `-c/--test-case` 要求匹配构建包装目录下同时存在用例与配置。Starry QEMU 还接受 `-c qemu/<subcase>` 和 `-c qemu/system/<subcase>`，用于运行 `qemu/system` 中的单个分组子用例。
- 旧的 `--test-group` 和 `--stress` 入口已删除。普通大型应用、压力、K230 和图形功能工作负载位于 `apps/starry`；nightly 性能及基准图像工作负载位于 `tests/benchmarks/starry`，通过 `cargo xtask starry app ... -t benchmark/<case>` 显式选择或运行各自脚本。
- `-l/--list` 列出所有发现的 Starry QEMU 或板卡用例。`qemu` 等构建包装目录本身没有运行配置时不进入列表。
- 公开 ID `qemu/system` 对应实体 `qemu/standard/system`。其功能分类下的子项目保留 `CMakeLists.txt` 与 `src/`，不再放独立 QEMU 配置；发现以当前叶目录 ID 为准，重复 ID 必须拒绝。按契约改名时同时核对 target、安装名、定向选择、profile 前缀与超时特例；旧名仅作历史记录，不另建 alias 或副本。
- 分组父配置可以用 `[[grouped_qemu_profiles]]` 的 `name`、`subcase_prefix`、`config` 将不同模拟器要求拆成互斥启动。`qemu_profiles::expand()` 保留全部未匹配项，并让定向子用例选择使用同一配置；不得用拆分跳过用例。AArch64 `perf-*` 独立使用 icount，普通 system 测试保留默认 MTTCG。

## 当前布局与共享启动

- `qemu/`是无build的环境容器，主共享构建包装为`qemu/standard`，原独立x86场景在`qemu/x86_64`；板端位于`board/<板型>`，公共代码在`common`。稳定CLI ID由Starry适配器统一解析，不能把物理路径改动当作删除旧选择的理由。
- 板端自带build的包装继续使用`board-<板型>/<case>`长ID，新`board/<板型>/<case>`路径仅作为兼容别名；复用父build的短ID保持。迁移必须核对全部板测ID与顺序，不能只验证普通板短ID。
- system仍是一个根CMake工程，递归收集分类下的真实项目并按原ID排序；宿主发现同一组叶项目，定向选择和缓存身份保持一致，不增加plan或suite登记。
- OpenRC/TTY合批保留两者原检查，先TTY、后服务/终端/关机。旧TTY选择进入复合case，不再默认独立启动。
- ARM OpenRC还承接原GICv2 boot步骤，显式`virt,gic-version=2`/A53/SMP4；旧GICv2裸名、公开ID和旧实体路径只在aarch64映射，其他架构拒绝，无架构list只显示ARM。CI同时承接旧删除路径；不得用全局无架构别名让其他架构的OpenRC冒充ARM启动覆盖。
- 板端在环境要求过滤、资产准备和构建完成后，按实际Cargo与完整boot配置比较。必须在`suite-policy.toml`的精确`[member."<公开 ID>"]`声明`shared_boot = true`或以`shared_boot_selectors`限定已验证的运行变体；同目录存在真实与虚拟流程时不得整体开启。优先使用测试环境预设DTB，需要指定树才显式设置；缺省/显式、cmdline、板型或地址不同不得猜测等价。
- 单步成员保留命令预算并累加整批上限；多步只能作为首成员、后继必须为单步且预算不超过首成员，整批沿用首成员总截止时间，保留原步骤超时，不逐步重置成员总预算。后继命令同时受自己的上限与整批剩余预算约束，这会比各自独立启动的总时间预算更严格。没有明确末步成功、存在被动步骤或第二个多步成员时保持独立。
- 上传文件同名不同内容必须占板前失败；完整批次成功后才报告成员通过，失败中止同批后项。普通OrangePi五项、虚拟robot-flow/UVC各一次，保留原CI命令与1/8CPU构建；真实机器人nightly不启用共享。缺环境只跳过对应成员。

- ARM64 的 `qemu/pid1` 还承接独占处理器亲和性检查。保留 `exclusive-affinity` 与 `qemu/exclusive-affinity` 的 ARM64 定向选择和两个成功标记。使用启动参数 `ax.exclusive_cpu=2`，普通四核测试仍共享全部处理器。
- 只测试根进程生命周期时，参考 `qemu/standard/pid1`，用 `host-initramfs.toml` 的 `init_project` 从独立 CMake 目录安装静态 `/init`。它与 `init_source` 互斥。保留磁盘、OpenRC 和文件系统测试的真实设备条件。
- 并发功能与长压力测试共用源码，通过 `STARRY_TEST_ROUNDS` 选择轮次。功能测试必须证明实际重叠和清理成功。完整轮次用 `cargo xtask starry app qemu -t stress/system-concurrency --arch <arch>`，测量性能用 `benchmark/`。
- 主测试容器通过 `TGOS_PREBUILT_ASSETS_DIR` 使用预装资源。新增磁盘或客户机软件包时，同步更新 `tools/containers/starry` 中对应架构清单或准备脚本，验证测试从本地取用资源。项目 Rust 依赖由 Cargo 按锁文件获取，不随镜像预装。

## QEMU 文件处理流水线

每个 QEMU 用例最多选择一种流水线：

- `plain`：没有附加文件目录，也没有 `test_commands`。直接启动共享根文件系统；根文件系统修补器只给选中的根磁盘应用 `snapshot=on`。
- `c`：用例目录含 `c/CMakeLists.txt`，通过 CMake 构建并把产物安装到根文件系统叠加层。
- `sh`：用例目录含 `sh/`，把脚本复制到客户机叠加层。
- `python`：用例目录含 `python/`，运行器在准备目录安装 `python3`，并把 `.py` 文件复制到 `/usr/bin/`。
- `grouped`：`qemu-<arch>.toml` 定义 `test_commands`；构建 `<subcase>/c/` 等子目录，并注入 `/usr/bin/starry-run-case-tests` 运行器。`qemu/system` 使用 `system/CMakeLists.txt` 作为一个根 CMake 项目，子用例的 `CMakeLists.txt` 和 `src/` 位于 `system/<功能分类>/<subcase>`，扫描 `/usr/bin/starry-test-suit/*`，并以 `STARRY_GROUPED_TESTS_PASSED` 为成功标记。`starry-run-system-tests` 为每个程序创建新的进程标识命名空间和挂载命名空间，从命名空间中的进程 1 重新挂载局部 procfs，派生普通测试进程，并依靠命名空间初始化进程退出清理所有后代，包括通过 `setsid()` 脱离的进程。单个分组子用例通过 `-c qemu/<subcase>` 或 `-c qemu/system/<subcase>` 运行。

需要注入文件的用例使用逐用例根文件系统副本，并在 `target/<target>/qemu-cases/.../cache/rootfs/` 缓存。`plain` 用例不复制根文件系统。复制与缓存流水线只负责注入文件；QEMU 写入隔离始终由根文件系统修补器负责。测试配置可省略 `rootfs_write_policy` 或设为 `"discard"`，禁止 `"persist"`。不要使用全局 `-snapshot`，因为它还会改变 VVFAT 固件系统分区、附加磁盘和闪存语义。

## 用例内容

每个 `qemu-<arch>.toml` 只描述运行行为，不描述构建配置：

- `args`：体系结构特定的 QEMU 参数；
- `to_bin` / `uefi`；
- `shell_check_steps`：用于普通、C、命令行或 Python 用例。主动执行命令的步骤使用 `shell_cmd`，首个命令步骤设置 `shell_prefix`，后续步骤可以继承。成功条件写在对应步骤的 `success_regex`；
- `test_commands`：用于分组用例，由 axbuild 生成检查步骤，与 `shell_check_steps` 互斥；
- `fail_regex`；
- `timeout`。

命令步骤使用 `[[shell_check_steps]]`。当前 ostool 配置解析器拒绝顶层的 `shell_prefix`、`shell_init_cmd` 和 `shell_init_steps`。较长命令优先使用多行 TOML 字符串。失败匹配规则要收窄，成功标记应稳定且唯一。具体配置见 [Starry 测试套件指南](../../../tests/system/starry/GUIDE.md)。

真实输入需要客户机先发布准备标记，再由配置中的 `qmp_steps` 发送宿主 QMP 命令。
分组交互声明真实 `subcase`，由 `prepare_configured_checks()` 按同一子用例选择过滤；
不得在所有定向测试中等待一个未选择程序的输入标记。交互与结果共用原 QEMU 截止时间，
不增加启动或关闭原失败匹配；只配合客户机自行启动的被动结果检查，不能与主动
shell 命令、单步超时或 `shell_check_groups` 的成员预算混用。
系统测试应读取真实事件并断言内容，不以 ioctl 或 QMP 接受命令替代功能结果。

## 失败传播

- 本节主要约束 Starry QEMU 测试。板卡测试继续使用 `board-<board>.toml` 和板卡运行器，并通过 `shell_check_steps` 中的 `success_regex` 和顶层 `fail_regex` 判断结果；板卡用例可以复用 C 文件构建器填充会话上传根目录。
- 真实失败必须传播到运行器。不得只打印失败消息，却让 `cargo xtask starry test qemu ...` 成功退出。
- `success_regex` 与 `fail_regex` 必须可靠区分成功和失败。`STARRY_GROUPED_TEST_FAILED` 等失败标记必须被 `fail_regex` 命中；只有所有必需子用例通过后才能输出总成功标记。
- 分组或系统包装脚本中，任一子用例失败都必须输出该子用例失败标记、抑制总成功标记、输出总失败标记，并向外层运行器返回非零结果。
- `qemu/system` 中每个程序使用独立 PID/mount namespace 和 procfs；清理必须回收整个 PID namespace，而非只终止原始进程组或会话。namespace 不隔离所有全局内核状态；runner 遇到任一非零状态即结束本次启动的测试，不启动下一项，不因 namespace 已回收而继续。
- system runner 同时提供每个 executable 独占的 `STARRY_TEST_TMPDIR`（不改写普通 `TMPDIR`，不替换 `/tmp` 挂载）。C case 可用 `common/include/test_framework.h` 的 `test_workspace_path()` 获得子路径；case 负责删除其中的文件和目录、卸载自建挂载及恢复外部状态，不能自行删除 runner 所有的根目录。namespace 回收后 runner 用 `rmdir` 验证目录为空，残留、无法清理或无法确认回收产生 `STARRY_SYSTEM_TEST_CLEANUP_FAILED`、状态 125，并停止后续 case。历史未迁移的固定路径和全局状态不会因此自动隔离，须逐项整理。
- 优先使用 common 的 `test_framework.h`，不复制同名头文件。清理与回读用 `CHECK_CLEANUP`，保证成功与失败路径均执行必要的回滚；`TEST_DONE()` 将清理失败报告为 `125`，优先于普通断言失败 `1`。没有得到 case 最终回滚结果的超时也必须停止本批。
- suite-owned fixture 负责显式建立共享基线，例如 cgroup2 根 `+pids` 与 `nsdelegate=false`；case-owned rollback 负责 case 自建挂载、子树、进程与临时状态。case 不得把恢复推迟到下一项，也不得把专用启动中的 suite 基线当成自己的资源去撤销。
- 先找已有契约及 suite；应用自身验证留在应用。新增用例须说明必要性、独有失败信号、最小覆盖和资源 owner 的失败清理。优先补现有 native C/LTP 断言或加入既有 suite，不新增 CI 行；只有硬件、启动配置确实不兼容，或被测全局语义不能安全恢复时才独立启动。

- 命令行包装脚本应在测试命令后立即保存 `$?`，再赋值、打印日志或清理。`status=failed` 等赋值会把 `$?` 重置为零，过早赋值会隐藏真实退出状态。
- 日志保持紧凑且可追踪：每个程序前输出开始标记，结束时输出包含程序路径和耗时的一条通过或失败结果，最后只输出一次套件汇总。不要在末尾重复逐程序耗时。
- 共享 `qemu/system` 运行器的逐程序默认超时保持 120 秒。只有确实同步密集的程序可以通过运行器内按名称匹配的明确条目延长，并通过运行器功能验证选择、生效和超时失败传播；复用通用规则测试，不按例外名称新增源码文本断言；不得提高默认值或把例外复制到各体系结构 TOML。`test-ext4-inode-unique` 为 240 秒。
- 逐程序超时后的 PID namespace 清理另有 30 秒上限。超时返回 `124` 表示回收已确认，但 case 自身回滚未获确认；回收超时还输出 `STARRY_SYSTEM_TEST_CLEANUP_TIMEOUT`，返回 `125`。两者均终止套件。隔离回归中的逃逸后代应阻塞在原始管道等待上，以迫使内核在发布不可捕获终止信号后唤醒它。
- CMake 配置、构建和安装命令成功时保持安静；失败时必须重放命令、标准输出、标准错误、退出状态和阶段上下文。预构建及客户机或 QEMU 输出保持实时。
- 启动 `debugfs` 前先决定根文件系统解压权限。直接执行 `rdump` 需要完整宿主所有权权限，否则先进入 `fakeroot`。Linux 上检查有效用户标识、完整用户与组标识映射以及有效 `CAP_CHOWN`；需要 `fakeroot` 但不可用时，在启动 `debugfs` 前失败；不得先输出再过滤所有权警告，也不得用更弱语义静默重试。非 Linux Unix 宿主（如 macOS）没有可用的 fakeroot：常见打包是 shell shim，会拆坏 `-R` 的引号参数并假成功退出 0，因此这些宿主直接执行 `debugfs`，解包后必须校验镜像顶层条目在暂存目录中存在，不得只信任退出码。
- `write_cross_bin_wrappers()` 统一选择交叉 binutils：存在 qemu-user 时执行 staging root 内的工具，否则执行宿主原生 `<gnu_tool_prefix>-<tool>`。`prebuild.sh` 优先使用 qemu-user；缺少时使用目标 `qemu-system-*` 和 9P 挂载执行同一脚本。不得跳过脚本，system emulator 的失败、提前退出与超时必须传播。
- 只有测试输出清楚跳过标记，且审查或用例注释解释环境为何不能要求成功时，才允许显式跳过。错误修复和回归 QEMU 测试在行为缺失时必须明确失败。

## 编辑规则

- 使用最接近的现有用例作为模板。
- 平台要求未实际变化时，保留体系结构特定启动参数。
- 只在完成对应体系结构验证后添加其配置。
- 同一用例目录不得定义多种流水线。
- C 用例通过 CMake `install()` 安装产物，使其进入客户机叠加层。
- 只有必须在准备根文件系统内执行的软件包或设置才使用 `prebuild.sh`。
- 分组用例的 `test_commands` 要与已安装客户机路径一致，并包含分组成功与失败匹配规则。
- `qemu/system` 的 C 子用例把程序安装到 `usr/bin/starry-test-suit`。共享准备放在 `system/prebuild.sh`，不要放在子用例的 `prebuild.sh`。体系结构特定子用例应生成明确跳过程序或在程序内跳过，不依赖子用例自己的 `qemu-<arch>.toml` 过滤。
- 板卡用例名和配置名应匹配真实板卡，例如 `board-orangepi-5-plus.toml`。
- 板卡用例可声明相对 `board-<board>.toml` 所在目录的 `session_files`。从本地查找到会话端点始终保持原相对路径，不添加别名或远端名称。需要下载会话文件或访问板卡侧服务地址时，在检查步骤的 `shell_cmd` 中使用 `${sessionFile:<relative-path>}`、`${boardServerIp}` 或 `${boardServerHttpBaseUrl}`。
- 目标具备可用网络驱动时，临时板卡测试文件默认使用会话文件。网络连接或动态主机配置协议路由可能晚于命令行提示符，应使用有界下载重试。只有目标无法取得会话文件，或正在验证持久共享根文件系统状态时才写入 Linux 根文件系统。
- 含 `c/CMakeLists.txt` 的板卡用例安装到 `target/<target>/board-cases/<case>/runs/<run-id>/upload/`。所有普通文件保持相对路径自动上传。生成文件不要列入 `session_files`；`ostool` 不会自动执行，仍需在检查步骤的 `shell_cmd` 中明确写出 `wget`、`chmod` 和运行命令。
- 普通大型板卡功能工作负载保留在 `apps/starry`；nightly 性能板卡基准位于 `tests/benchmarks/starry`，通过 `-t benchmark/<case>` 显式选择。含 `rust/Cargo.toml` 的 Starry 应用可用 `starry app board` 把静态辅助程序交叉编译到逐次运行的会话上传根目录；其 `init.sh` 必须通过超文本传输协议显式下载 `${sessionFile:usr/bin/<program>}`、设置可执行位并运行，禁止通过安全外壳协议部署或预装到持久根文件系统。

## 验证

按受影响的架构、用例或应用选择 `xtask` 命令；下列命令是定向验证示例，不要求在提交拉取请求前逐项执行：

```bash
cargo xtask starry test qemu --arch riscv64 -c <case>
cargo xtask starry test qemu --arch aarch64 -c qemu/system/<subcase>
cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/rt_sigprocmask01
cargo xtask starry app qemu -t stress/git --arch riscv64
cargo xtask starry test board --board orangepi-5-plus --test-case <case>
```

修改 `tools/axbuild` 下 Rust 逻辑时，还要按仓库规则运行格式化和定向静态检查：

```bash
cargo fmt
cargo xtask clippy --package axbuild
```

## 常见错误

- 同一工作区检出中不得并行运行多个 `cargo xtask starry test qemu`。
- `tests/system/starry` 不是 Cargo 软件包，不要在其中添加 `Cargo.toml` 或 `src/`。
- 不要依靠构建分组名区分 QEMU 与板卡；前者由 `qemu-<arch>.toml` 发现，后者由 `board-<board>.toml` 发现。
- 普通大型应用、压力、K230 和图形功能工作负载留在 `apps/starry`；nightly 性能及基准图像工作负载放在 `tests/benchmarks/starry`，不要移入 `tests/system/starry`。
- 用例需要对称多处理时，应选用合适的构建分组或配置，例如 `qemu`，不能只添加 QEMU `-smp` 参数。
