# Starry 测试套件维护指南

本文档说明 `tests/system/starry/` 的当前目录约定，以及
`tools/axbuild/src/test/normal/starry/mod.rs` 和 `tools/axbuild/src/test/` 如何发现、构建和运行这些用例。

测试设计统一遵循 [test-quality](../../../.agents/skills/test-quality/SKILL.md)：优先复用或增强完整功能验证，错误输入的拒绝、状态保持和资源回收并入所属功能，不逐参数或 errno 拆测。本指南中的 case 选择、成功标记和 LTP 完成数量用于运行可信度，不因去重而削弱。

四架构 QEMU 持续集成使用[预装测试镜像](../../container/README.md#13-starry-预装测试环境)。根文件系统、LTP、客户机软件包和固件由镜像提供，资源缺失时应修复镜像。项目 Rust 依赖由 Cargo 根据当前提交按需获取。

## 系统套件策略

`cargo xtask test check` 校验产品输入和宿主准入，不读 GitHub；CI 归属由
`cargo xtask ci check` 核验。普通用例不需要策略文件。`suite-policy.toml`
按目录从 `[defaults]`、`[target.<arch-or-board>]` 到 `[member."<公开 ID>"]`
应用规则。能力 `requires`、输入 `inputs` 和环境变量名逐级累加。缺少或空的
`required_env` 会阻塞，`optional_env` 只跳过对应记录。计划只显示变量名，不显示值。
`shared_boot` 和 `shared_boot_selectors` 只能写在精确成员规则内，不向子 ID 传递。
例如：

```toml
[member.wifi-network-smoke]
optional_env = ["STARRY_WIFI_SSID"]
shared_boot = true
```

`cargo xtask test qemu --os starry --arch x86_64 --portable --plan` 只看默认
资源下不需要专用宿主能力或受保护输入的 `main` 记录。省略 `--portable`
会选择完整层级；有专用限制时可按 `--resource` 分开执行。`--plan --json`
版本 2 报告范围、跳过和环境阻塞，但不构建、不申请板卡。

## 一次性外部 QEMU 运行

需要运行已经准备好的独立 rootfs、但仍复用 Starry 构建、成功判定和覆盖率导出链路时，
可以给 `starry test qemu` 同时提供三个外部输入：

```bash
cargo xtask starry test qemu \
  --build-config /absolute/path/build.toml \
  --qemu-config /absolute/path/qemu.toml \
  --rootfs /absolute/path/rootfs.img
```

三个参数必须成组出现，并与 `--arch`、`--target`、`--test-case` 和 `--list` 互斥。
构建配置负责给出目标；QEMU 配置负责成功、失败和超时判定。外部 rootfs 总是以
`snapshot=on` 接入，客户机写入不会落回原镜像。

如需复现某个既有内核制品，可再传入位于 Cargo target 目录之外的绝对路径
`--fixed-elf /absolute/path/starry`。运行器仍先完成当前源码构建并生成 `.axbt` sidecar
后处理，再比较构建产物和固定 ELF 的架构、入口以及装载与覆盖率 section；验证成功后
只从固定 ELF 的临时副本启动，因此不会改写固定文件本体。

调用方需要直接观察 QEMU Machine Protocol 时，可在自己的外部 QEMU 配置中声明
`-qmp` 参数。运行器不连接或解释该端点；socket 生命周期、协议协商、事件解释和命令
发送均由调用方负责。

构建配置显式设置 `AXTEST_COVERAGE = "y"` 时，运行器启用 Starry 的软件包级覆盖率
feature，等待客户机写入测试专用 `/proc/starry-test-coverage`，由宿主导出
`coverage/starry-<target>.profraw` 后再结束 QEMU。这个入口不参与
`tests/system/starry` 的用例发现或 CI case 路由。

手工排查 Linux → Starry kexec 接收流程时，使用 [apps/starry/linux-kexec](../../../apps/starry/linux-kexec/README.md)（`app.toml` 声明 `automatic = false`，不参与主 CI 与夜间任务）。主 CI 通过 `boot/someboot/tests/direct_boot_handoff_contract.rs`、`tools/axbuild/src/starry/build.rs` 的 AArch64 `Image` 头校验以及 `qemu/standard/host-initramfs`（AArch64 与 RISC-V）等效覆盖对应交接不变量。

## 发现规则与当前目录

当前目录职责、命令、CI范围和增删改约束见[README](README.md)。实体目录按QEMU/板端和功能分类，公开测试ID保持稳定：`qemu/system`对应`qemu/standard/system`，`qemu/<subcase>`对应分类内的同名项目；原AHCI、timer、E1000选择保持。旧TTY选择进入OpenRC/TTY复合case。

- QEMU先发现匹配目标的`build-<target>.toml`构建包装，再发现`qemu-<arch>.toml`运行case；`qemu/`总容器不含build。
- x86_64 的 [KVM 接口测试](qemu/x86_64/kvm/README.md) 保留无 VMX 的常规覆盖。`qemu/x86_64/kvm-vmx` 设置 `[axbuild] standalone = true`，仅按需运行。缺少嵌套 VMX 时记录未验证。
- `nixos/` 使用独立的测试 flake。运行 `cargo xtask starry test nixos --list` 查看用例，在 x86_64 Linux 上用 `cargo xtask starry test nixos --arch x86_64 -c boot` 手动验证启动。环境要求见 [NixOS 用例说明](nixos/README.md)。
- 构建包装可多层嵌套，例如`qemu/standard`和`qemu/x86_64/e1000`，不能让上层build遮蔽下层独立配置。
- 板测通过`board-<selector>.toml`发现，解析最近的build配置；selector不等于真实board_type。
- system根CMake跨功能分类收集项目，项目ID由叶目录名确定，必须唯一；CMakeLists和src一起放，不把功能分类当成独立启动。
- 显式case选择必须存在并支持对应架构，未知或空选择报错。`--list`显示公开ID；没有新增plan或suite清单。
- 板端requirements中的环境缺失明确记skipped，不构建/占板。shared_boot或shared_boot_selectors声明已验证的共享生命周期；仅首成员允许多步，后续单步沿用各自命令上限并共享首成员总截止时间。OrangePi普通五项、虚拟流程/UVC各一次启动，DTB优先环境预设；AKA在原无线条件齐备时boot/YOLO/USB/VDEC/Wi-Fi五项一次启动，保留原设备树与安全熵注入；真实机器人nightly保持独立。详细条件见[README](README.md#板端共享启动)。
- 原`--test-group`、`--stress`不恢复。大型应用、压力、K230和图形工作负载仍在apps，性能采样在benchmarks。

```text
starry/
  common/{runner,cmake,include,network}/
  qemu/
    standard/
      build-<target>.toml
      system/
        CMakeLists.txt
        prebuild.sh
        qemu-<arch>.toml
        <功能分类>/<subcase>/
          CMakeLists.txt
          src/
      pid1*/
      openrc/
      host-initramfs*/
    x86_64/{ahci-single,timer-preemption,e1000}/
  board/<板型>/
    build-<target>.toml
    <case>/board-<selector>.toml
```

### AArch64特殊执行环境

AArch64 默认执行 17 个外层用例，共启动 QEMU 19 次，内核自测另计。OpenRC 使用四核 `virt,gic-version=2`，依次执行 GICv2 启动、终端、服务和关机检查。旧选择 `qemu/gicv2-boot` 在 AArch64 上运行整个 OpenRC 批次，在其他架构上报错。普通系统测试使用 GICv3，与 OpenRC 共享标准内核。

ARM64 的 `qemu/pid1` 使用标准内核和四核 GICv3 环境。启动参数 `ax.exclusive_cpu=2` 仅为本次启动保留逻辑处理器 2。`test_child_affinity` 在安装信号处理程序前派生子进程，验证默认掩码为 `0xb`、混合请求只保留共享处理器、纯独占请求返回 `EINVAL` 且原掩码不变。父进程回收子进程后继续检查 PID 1 的信号、孤儿收养及线程退出。必须依次收到 `AFFINITY_PASSED` 和 `STARRY_PID1_PASSED`。原 `-c qemu/exclusive-affinity` 可定向运行完整批次。

持续集成仅在 ARM64 完整功能测试任务内设置 `CARGO_PROFILE_RELEASE_LTO=thin`，两条测试命令共用该设置。正式发布和性能测试保留工作区的完整链接时优化。动态调试的并发写入通过 `STARRY_TEST_ROUNDS` 选择每线程 16 轮功能检查或夜间 `stress/system-concurrency` 的 128 轮压力检查。

### CI路径路由

`ci_suite.py`解析当前物理配置与稳定ID；分类中的单项目变更选择同名项目，公共helper选择其已注册消费者。迁移diff中的旧路径也解析到当前责任项目。手动/未注册case不会因为归位自动接入CI。

### 根扩容与挂载夹具

`system/root-growth-aarch64.toml`仅扩大本次临时rootfs，向被测程序传入目标容量，不修改共享归档或源镜像。`readonly-mount-aarch64.toml`复用相同测试程序，并额外构造FAT根分别检查物理可写/物理只读，三次启动均保留。

## qemu/system 聚合

公开 `qemu/system` 选择器指向 `qemu/standard/system/qemu-*.toml`，在 SMP4 普通 profile 中聚合系统类子测例；ARM额外profile保持显式启动。项目按功能分类存放，每个项目保留自己的CMake与实现：

```text
qemu/standard/system/<功能分类>/<subcase>/
  CMakeLists.txt
  src/
```

子测例目录不要再放 `qemu-*.toml`。架构过滤不能依赖子目录下的 runtime config，而应在代码或 CMake 中显式处理。

`system/qemu-*.toml` 的 `test_commands` 统一调用
`/usr/bin/starry-run-system-tests`。该 runner 稳定排序并扫描
`/usr/bin/starry-test-suit/*`，为每个 binary 建立独立 PID 和 mount namespace，并重挂载
绑定该 PID namespace 的 procfs。最小 namespace-init supervisor 等待 binary 主进程并保留
其退出结果，随后以该结果退出；每个子测例默认最多运行 120 秒，超时后 outer runner 会杀死
namespace init，内核通过 PID namespace shutdown 路径清理并回收全部 descendants。后代即使
调用 `setpgid()` 或 `setsid()` 也不能逃出这个所有权边界。所有子测例
通过后打印：

这些配置同时声明 `grouped_command_selection = "preserve_all"`，表示单子测例过滤只裁剪
要构建的 C subcase，不把共享聚合器误当作某个 subcase 的直接命令。

```text
STARRY_GROUPED_TESTS_PASSED
```

system runner 会为每个 binary 单独创建 PID namespace 和 mount namespace。namespace
中的 PID 1 先把挂载传播设为 private，重新挂载该 namespace 独有的 procfs，再 fork
普通测试进程；这样测试不会受到 PID 1 特殊信号语义影响。测试进程结束或超时后，退出
namespace init 会统一终止并回收该 namespace 中的全部后代，包括调用 `setsid()` 逃离
原进程组的进程。不得把跨 binary 的清理建立在 process group 或 session 上。

runner 同时为每个 binary 创建独占的 `STARRY_TEST_TMPDIR`，它是共享根文件系统中的
普通目录，不会改变 `TMPDIR` 或覆盖 `/tmp` 挂载。新 C 用例使用
`test_workspace_path(buf, sizeof(buf), "resource")`（来自 `common/include/test_framework.h`）
获得独占子路径；参考 `system/devices/test-tty-foreground-read` 的 devpts 生命周期。
case 负责删除自己创建的所有子项、卸载挂载、恢复全局状态，但不删除 runner 拥有的根目录。
namespace 回收后 runner 用 `rmdir` 检查它为空；失败时记录
`STARRY_SYSTEM_TEST_CLEANUP_FAILED`（包含 case、路径和原退出状态），返回 `125`。
不能通过递归删除残留或在下一测试 setup 中补偿清理。旧测试不使用该目录的资源仍需显式清理。

PID/mount namespace 不等于全局隔离。采用 **suite-owned fixture** 与
**case-owned rollback**：选中 `cgroup-basic`、`cgroup-pids` 或 `test-cgroup-ns` 时，
suite 在首个 case 前建立 cgroup2 根 `+pids`、`nsdelegate=false` 基线并撤下准备挂载。
根 `+pids` 在本次启动内不可逆，由 suite 而非单个 case 拥有；case 仍须回收自己创建的
进程、子树、挂载等资源。`cgroup-pids` 若临时切换 `nsdelegate`，应恢复 suite 建立的
`false` 基线，通过 delegated root 的写入权限验证恢复，不声称还原任意外部原值。
需要验证不可恢复的全局变更时使用独立启动，不把它夹在共享批次中。

成功或失败都要执行回滚并核验恢复后的状态。C 用例用 `CHECK_CLEANUP` 检查清理和回读；
`TEST_DONE()` 对普通断言失败返回 `1`，清理失败优先返回 `125`。runner 基础设施失败也
返回 `125`；逐程序超时即使已回收 namespace，仍不能证明 case 自身回滚，返回 `124`。
任何非零状态都 fail-stop：保留失败诊断，打印 `STARRY_SYSTEM_TEST_ABORTED` 的
`not_run`（未执行数），不再运行本次启动的后续 case，也不输出整批成功标记。

`test-case-task-isolation` 是有意跨 binary 的顺序场景：第一个程序发布锁以及自己的
workspace 路径，第二个检查后代已释放锁、前一个 workspace 已不存在且当前路径不同，
并删除共享 marker。独立普通用例不应采用这种跨程序状态共享方式。

日志为每个 binary 保留一条开始标记和一条带耗时的完成结果，失败结果还包含退出码；
suite 结束时只打印一条总数、成功数、失败数和总耗时汇总，不再重复输出一份逐项
timing 列表。例如：

```text
STARRY_SYSTEM_TEST_BEGIN: /usr/bin/starry-test-suit/mytest
STARRY_SYSTEM_TEST_PASSED: /usr/bin/starry-test-suit/mytest elapsed_s=0.012
STARRY_SYSTEM_TEST_SUMMARY: total=1 passed=1 failed=0 elapsed_s=0.012
```

开始标记用于在超时时定位卡住的 binary；失败时保留该 binary 的原始输出、
`STARRY_SYSTEM_TEST_FAILED`、退出码和耗时。

### LTP 接管范围

后续 syscall 测试逐项迁移的断言映射、覆盖损失和验证状态记录在
[`MIGRATION.md`](../../../tools/ci/ltp-syscalls/MIGRATION.md) 与
[`migration.csv`](../../../tools/ci/ltp-syscalls/migration.csv)。该清单包含待审计项，
不能把候选数量当成已经完成的迁移数量；每个原程序保留独立账本记录。已合入的 PR #2322
处理了 13 个原程序（9 项部分替代、4 项无等效清理）。先前续迁批次及
`bug-linkat-flags-symlink` 的 `linkat01` 部分替代见
[`NEXT.md`](../../../tools/ci/ltp-syscalls/NEXT.md)。2026-09-14 全量续迁从
85 个共同 LTP 用例、2 个 x86_64 旧入口用例的基线开始；该数量是迁移前累计集合，
不是本轮成功数量。两个 native 隔离回归单独计数，本轮结果见该文档第 5 节。

账本的 `source`、`program`、原处置和验证记录描述迁移时的事实，不是当前选择器。
以 `qemu/standard/system/<功能分类>/<叶目录>/CMakeLists.txt` 核对当前 target 和安装名，
定向执行用 `-c qemu/system/<叶目录>`。按契约重命名不减少测例数量；迁移中退出的未覆盖场景以账本为准。新增测试先说明已有契约及 suite 的缺口、
独有失败信号、最小覆盖和失败回滚所有权；应用自身验证归应用，默认只增加 suite 成员。

原内存策略 native 用例已退出；固定 LTP 构建未启用 NUMA 支持，
当前没有相应的正式 LTP 覆盖。处置及验证边界见迁移账本。

`qemu/standard/system/ltp/ltp-syscalls` 使用根文件系统中的 Linux Test Project
`20260529`（上游 commit `3a64d78f58bdceba93ed321e91215fb969a047ed`）。
进入 LTP 阶段时，系统测试程序核对一次 `/opt/ltp/Version`，扫描一次
`runtest/syscalls`，为本次选中的每项测试记录唯一的非空命令。缺项、重复或版本不符均会使本批次失败。
每项测试仍由独立脚本检查可执行文件，按 `STARRY_LTP_COMMAND` 传入的参数执行并传播退出码。
脚本回放输出时同时检查结果。即使上游返回 0，出现 `TCONF`、`TBROK`、`TFAIL` 或缺少
`TPASS` 也会失败。
`minimum-passes.txt` 保存从固定上游源码核实的完成数量契约；例如 `execve03` 必须完成
六个 errno 用例，不能把“前四项通过后进程被错误替换、随后退出 0”当成成功。
`CMakeLists.txt` 把该门槛写入每个 wrapper，兼容新旧 LTP 输出中 `TPASS` 的空格差异。
这些门槛不从历史绿色日志推导，也不随共同集重新生成而丢失。
`filesystem-passes.txt` 另行约束上游 `all_filesystems` 用例在指定文件系统内的
`TPASS` 数量：ext4 未执行时，即使 tmpfs 已通过，wrapper 也必须失败。
LTP 分组的共享 prebuild 安装 e2fsprogs，CMake 把 `mkfs.ext4`、配置及运行依赖
注入测试镜像；wrapper 的 PATH 包含 sbin。不得通过隐藏格式化工具或只运行 tmpfs
来报告 ext4 测试迁移完成。
LTP 分组还安装 `ltp-isolation-exit-fs`，在 native 阶段验证活跃 cwd 阻止卸载及
退出通知前释放 cwd，以及 loop 挂载、bind 别名和 lazy detach 的最终释放。
回归还在最后关闭时留下脏页，再重新挂载核对写回结果。这些是运行设施的配套回归，
不是上游 LTP 用例，不计入 `cases.txt` 或共同集数量。
`ltp-isolation-access-context` 同样属于 native 配套回归：验证访问检查中的真实／有效
凭据、目录搜索及空路径，以及 bind 别名和命名空间副本中的共享只读状态。
它同时核对 `statfs`、`/proc/self/mountinfo` 和 `/proc/mounts` 的实际报告。
仅特定体系结构存在的 syscall 用 `cases-<arch>.txt` 补充共同清单，CMake 根据
`CMAKE_C_COMPILER_TARGET` 的架构前缀加载。`cases-x86_64.txt` 中旧 `epoll_create`
入口用例只在 x86_64 执行，不能把其他架构不存在该入口的 `TCONF` 放行。
体系结构专有项分别核对对应目标的原始日志，不参加四架构共同集求交。
system runner 即使使用 `--capture-failures`，也会回放 LTP 阶段成功用例的输出，
使四架构共同集生成器能够核对 `TPASS` 完成数量；原生 C 阶段仍只回放失败输出。
`redirect_output` 和 `replay_output` 通过同一匿名 memfd 保存和回放输出，避免
捕获文件的写入权阻止测试将 `/tmp` 重新挂载为只读。`run_isolated_case` 在创建
命名空间前清空输出并回绕偏移，防止启动失败时混入前一程序的日志；创建、重置或
回放失败均使运行器返回错误。

需要宿主交互的原生 C 程序可用 `--live-control <binary-name>` 显式取得实时控制通道；
该选择只作用于本批次实际包含的同名程序，不改变其他程序的文件描述符。
运行器在该子进程 exec 前复制原 stdout，通过 `STARRY_TEST_CONTROL_FD` 传递描述符，
普通 stdout/stderr 仍按原策略写入 memfd。程序调用 `test_control.h` 的
`test_control_ready()` 发送准备标记并关闭这条一次性通道，使宿主能在程序等待期间响应。
直接运行时没有该环境变量则使用 stdout；显式但无效的变量会报错，不会退回捕获输出。
默认 runner 只扫描 `/usr/bin/starry-test-suit/`。`test-io-pgetevents`、
`test-io-getevents` 和 `test-io-submit` 都是默认成员：前两者在
`min_nr`/`nr` 与有界完成等待对齐后，已在 x86_64 与 aarch64 客机上全量通过并迁回
分组；安装到 `/usr/bin/starry-known-fail/` 的探针不计入默认 guest 执行，编译成功
或旧失败记录都不等于当前提交已实跑。

system runner 固定分成两个顺序阶段：先按名称执行剩余的原生 C binary，再执行所有
`ltp-syscalls-*` wrapper。两个阶段仍对每个 binary 分配独立 PID/mount namespace，日志用
以下 marker 明确阶段边界；只有全部 binary 返回 0 后才打印
`STARRY_GROUPED_TESTS_PASSED`：

```text
STARRY_SYSTEM_PHASE_BEGIN: native-c
STARRY_SYSTEM_PHASE_END: native-c
STARRY_SYSTEM_PHASE_BEGIN: ltp-syscalls
STARRY_SYSTEM_PHASE_END: ltp-syscalls
```

`tools/ci/ltp-syscalls/probe-cases.txt` 保存历史批次及 bugfix/syscall 全量续迁审计过的
官方 LTP 候选，包括
process/namespace/pidfd/ptrace、futex/pipe/poll/epoll/socket、scheduler/affinity/timer/
membarrier，以及 mmap/mprotect/memfd/perf。更新共同集时，先让候选集在四架构分别完成
probe 并保存完整日志，再运行：

```bash
tools/ci/ltp-syscalls/generate-common.sh \
  tools/ci/ltp-syscalls/probe-cases.txt \
  tests/system/starry/qemu/standard/system/ltp/ltp-syscalls/cases.txt \
  x86_64.log aarch64.log riscv64.log loongarch64.log
```

生成器只保留四份完整 LTP 阶段日志中都出现 `STARRY_SYSTEM_TEST_PASSED`，并且对应
输出中没有 `TCONF`、`TBROK`、`TFAIL`，且满足同一 `minimum-passes.txt` 完成门槛的 testcase，
再按静态排序冻结 `cases.txt`。旧日志即使错误打印了通过标记，缺失的完成项也会使它失去候选资格。
`qemu/system/ltp-syscalls` 运行目录只保存该最终 manifest 和 wrapper 生成资产。修改候选集、LTP
版本或镜像内容后必须重新进行四架构 probe，不能依据单一架构或历史 TODO 清单手工放行。

这次接管的边界有意收缩：PR #1775 新增或修改过可执行 C 源码的 Starry cases 从发现
流程中整项移除，由最终共同集中的官方 LTP 结果承担回归；原 C cases 中 LTP 没有表达的
自定义断言不再保留，也不再宣称仍被覆盖。ArceOS C 测试仍由 ArceOS 自己的测试入口维护。
性能基准 `tests/benchmarks/starry/wakeup-latency-bench` 作为独立 Starry app 保留，供后续调优使用。

逐项 syscall 迁移以 `tools/ci/ltp-syscalls/migration.csv` 为账本。按当前工作约定，
候选 LTP 出错时保留原测试，记录候选、失败架构、错误输出和证据路径后暂缓，先处理
无需修复且四架构通过的替换。暂缓不是通过，不删除失败候选，也不放宽 wrapper 的失败
传播或完成数量检查。已完成替换仍须逐项记录未承接的断言。2026-09-14 续迁范围是当前
`bugfix-*` 与 `syscall-*` 原程序：允许部分覆盖，不为覆盖缺口补写自定义测试；完全没有
对应 LTP 的原程序保留。逐项按名称处理，失败后继续下一项，遍历完全部清单；本轮完成验证后提交拉取请求，不创建
缺陷议题。续迁批次遵循同一规则，测试失败时
不修改内核、上游逻辑、完成数量或超时来接入候选。停机同步对照本机 Linux v7.1 PREEMPT_RT 的命令锁、禁止抢占及阶段确认
逻辑；wait 重启与信号通知确认修复的范围、源码依据和红绿证据分别记录在
`MIGRATION.md` 第 7、8 节。

最新续迁以同一 syscall 的正式 LTP 覆盖为接管条件。原生程序退出门禁时，
LTP 未覆盖的输入和后置条件也随之移除，逐程序记录在 `migration.csv`。
本轮范围与验证结果见 [续迁记录](../../../tools/ci/ltp-syscalls/NEXT.md#描述符内存与命名空间)。

定向运行累计 LTP 集合使用 `cargo xtask starry test qemu --arch <arch> -c qemu/system/ltp-syscalls`；
只运行一个 LTP testcase 使用
`cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/execve03`。
单项名称须位于 `cases.txt` 或对应架构的 `cases-<arch>.txt`；无效名称在构建前报错。
单项运行仅安装该 testcase 的 wrapper，不执行整组专用的两个 native 隔离回归；
wrapper 原有的 LTP 版本、`TPASS` 完成数量及文件系统检查仍然生效。
完整系统验证使用 `cargo xtask starry test qemu --arch <arch> -c qemu/system`。四个架构
`x86_64`、`aarch64`、`riscv64`、`loongarch64` 在同一工作区串行执行，只有实际完成的
测试结果才能计为通过。

子测例 CMake 产物应安装到：

```cmake
install(TARGETS mytest RUNTIME DESTINATION usr/bin/starry-test-suit)
```

串口/TTY 事务回归由 `qemu/system/test-tty-termios-transaction` 覆盖。它在真实
`/dev/ttyS0` 上验证配置错误不会发布新 termios，旧式 `TCSETS`、`TCSETSW` 和
`TCSETSF` 修改回显时保留自定义波特率，并让普通输出与 `TCSETSW2`、`TCSETSF2` 并发。
测试还通过 PTY 验证 `TCSETSF2` 在配置事务完成后清理旧输入。
该子目录不放自己的 `qemu-*.toml`，而是由 `qemu/system/qemu-*.toml` 的统一 SMP4 guest
承载。单独运行四个架构时使用：

```bash
cargo xtask starry test qemu --arch x86_64 -c qemu/system/test-tty-termios-transaction
cargo xtask starry test qemu --arch riscv64 -c qemu/system/test-tty-termios-transaction
cargo xtask starry test qemu --arch aarch64 -c qemu/system/test-tty-termios-transaction
cargo xtask starry test qemu --arch loongarch64 -c qemu/system/test-tty-termios-transaction
```

同一 grouped runner 还必须保留 `test-tty-flush` 和
`tty-bugfix-bug-raw-terminal-polling`。前者保持 `TCIFLUSH`、`TCOFLUSH`、`TCIOFLUSH`
以及串口 output flush 的断言，后者保持 raw mode 下 `poll()` 超时的原有成功/失败条件。
`tty-console-input-burst` 继续作为独立 shell-injection case，不迁入 grouped runner。

`qemu/riscv64-serial-irq` 包含两个独立的 SMP4 场景，分别使用
`virt,aia=aplic-imsic` 和 `virt,aia=none`。在实际运行时串口上等待用户进程阻塞后，
宿主逐轮发送短输入和一段超过 FIFO 容量的连续输入。客户机核对收到的字节和
`/sys/kernel/debug/serial_irq` 的 UART RX 回调计数（串口行的第三列），并通过
`/proc/interrupts` 确认定时器中断继续推进。
现有 RISC-V CI 命令自动发现两种场景。可以定向运行：

```bash
cargo xtask starry test qemu --arch riscv64 -c qemu/riscv64-serial-irq
```

如果某个 C 子测例只支持部分架构，优先使用 `system/common/starry_arch_filter.cmake`
生成 skip 二进制。skip 输出要清楚说明目标和原因，并返回 0。

## QEMU 参数约定

`system/qemu-x86_64.toml`、`system/qemu-aarch64.toml`、`system/qemu-riscv64.toml`
需要同时覆盖常规系统回归、DRM、evdev 和 USB：

- NVMe 主启动盘 `disk0` 使用 Alpine rootfs，统一配置
  `max_ioqpairs=64,msix_qsize=65`，不回退到 `virtio-blk`。
- `virtio-net` 提供基础网络。
- `virtio-gpu`、`virtio-keyboard`、`virtio-tablet` 支持 DRM/evdev。
- `nec-usb-xhci,id=xhci,msi=off,msix=off`、`usb-audio`、`usb-storage` 支持 USB 回归。
- USB storage 第二盘使用 `${workspace}/target/axbuild/rootfs/rootfs-<arch>-busybox.img`。

`system/qemu-loongarch64.toml` 不带 xHCI、USB audio 或 USB storage。对应 build config
也不启用 `ax-driver/xhci-pci`。USB 测试程序仍会被构建并安装，但在 loongarch64 guest
内立即打印 skip marker 并返回 0，不能访问 USB 设备。

## QEMU 用例类型

运行器会根据 case 目录内容选择一个 asset pipeline。一个 case 只能使用一种 pipeline。

默认 Alpine 镜像在启动前准备 BusyBox init 与 OpenRC。分组 runner 由
`starry-autorun` 服务执行，终端由 BusyBox init 重新拉起；测试命令结束不再等同于
根 PID 1 退出。`qemu/pid1`、`qemu/pid1-exit`、`qemu/pid1-exit-thread` 和 `qemu/pid1-fault` 通过 `host-initramfs.toml` 的 `init_project` 指定用例目录下的 CMake 工程，
将静态链接程序安装到归档的 `/init`，验证根 PID 1 的信号、回收语义、两种退出入口与同步缺页；`qemu/openrc` 验证服务管理和终端重新拉起。

`qemu/host-initramfs`、`qemu/host-initramfs-disk-fallback` 与 `qemu/host-initramfs-switch-root` 在 case 目录放置
`host-initramfs.toml`，其中 `source` 指向工作区内的归档目录；可选的
`init_source` 指向 AArch64 或 RISC-V 的独立 C 源码，同目录须有对应的入口汇编。该选项与 `init_project` 互斥。
axbuild 在运行前用 clang/lld 编译 `/init`、构建 `newc` 归档，再交给 QEMU。
运行配置不要再写固定 `initramfs` 路径。内存根用例不接磁盘，磁盘回退用例
显式配置主 rootfs drive；两者分别检查 `/init` 优先和无 `/init` 时的 `root=`。

`cargo xtask starry test qemu --arch aarch64 --test-case qemu/minimal/host-initramfs-minimal` 使用同一个
`/init` 验证关闭默认功能的构建。首个用户进程读取内存根文件、创建本地套接字，并检查
IPv4、IPv6、链路层和虚拟套接字，以及网络、图形、输入和 USB 设备入口均不可用。成功时输出
`STARRY_INITRAMFS_MINIMAL_PASSED`。

`python3 tools/ci/starry_openrc_boot.py --arch <arch> --output <目录>` 另外在私有镜像副本上
通过 `cargo xtask starry qemu` 连续启动两次，检查服务注册持久化、正常关机及重启的 QMP
事件。它不修改 tests/system 的 discard 策略；单纯匹配服务停止日志不能替代电源终态证明。

| Pipeline | 触发条件 | 行为 |
| --- | --- | --- |
| `plain` | 无 `test_commands`，且无 `c/`、`sh/`、`python/` | 直接启动共享 rootfs，由 rootfs patcher 仅对主 rootfs drive 设置 `snapshot=on` |
| `c` | case 目录下存在 `c/` | 使用 CMake 交叉编译，安装产物到 rootfs overlay |
| `sh` | case 目录下存在 `sh/` | 将 shell 脚本注入 `/usr/bin/` |
| `python` | case 目录下存在 `python/` | 在 staging rootfs 中安装 `python3`，并注入 `.py` 文件 |
| `grouped` | `qemu-<arch>.toml` 中存在 `test_commands` | 构建子目录资产，注入 grouped runner 需要的 guest 程序 |

`Starry::test_qemu()` 为每个构建组创建 `TestRootfsScope`，组内复用解包镜像，
完成该组或因错误退出后释放其独占目录。基础压缩归档继续复用，显式用户磁盘不进入
清理范围。首次准备 Alpine 时，`Storage::pull_rootfs_image_with_prepare()` 在尚未发布的
解包文件中完成 OpenRC 配置，再原子发布，避免同时保留两份完整基础镜像。

Pipeline case 会创建每个 case 独立的 rootfs 副本。`CaseRunDirectory` 在资产准备开始时
取得本次运行目录的所有权，并在准备、配置或运行结束的成功与失败路径释放目录。
测试组的派生资产和本地注入后镜像缓存也位于该组的独占目录，组结束一起释放，避免重复
执行测试集累积大镜像。持续集成不写入注入后镜像缓存；共享下载缓存及预先存在的基础
镜像不由测试组删除。

plain case 不复制 rootfs。所有 tests/system pipeline 都由 rootfs patcher 对实际主 rootfs
drive 应用 `snapshot=on`，保证正常退出、panic 或强制终止时 guest 写入不落回源镜像；
不会使用会同时改变 VVFAT ESP、额外数据盘或 pflash 语义的全局 `-snapshot`。
Pipeline 创建的副本只负责资产注入，不承担 QEMU 运行期写隔离。

需要 staging rootfs 的 pipeline 依赖 `debugfs` 和 `fakeroot`。xtask 会在启动
`debugfs rdump` 前检查 EUID；Linux 上还会检查 UID/GID identity mapping 和有效
`CAP_CHOWN`。只有能完整恢复 guest ownership 时才直接提取，否则预先进入
`fakeroot`，避免产生大量权限警告。如果此时缺少 `fakeroot`，xtask 会在启动
`debugfs` 前明确失败，不会先执行再过滤警告或静默回退。

C、分组 C 和 Rust 资产通过 `write_cross_bin_wrappers()` 统一选择 binutils：优先使用
qemu-user 执行 staging root 内的工具，否则使用宿主原生 `<gnu_tool_prefix>-<tool>`
交叉工具。原生模式仍需要目标 sysroot；缺少任一所需工具会在构建前失败。
`prebuild.sh` 始终在目标 Alpine 环境执行：优先使用 qemu-user，缺少时使用目标
`qemu-system-*` 和 9P 挂载执行同一脚本；失败必须传播，不得跳过脚本或测试。

## QEMU TOML

每个 `qemu-<arch>.toml` 定义运行配置，而不是构建配置。常用字段如下：

| 字段 | 说明 |
| --- | --- |
| `args` | QEMU 参数，`${workspace}` / `${workspaceFolder}` 会解析为仓库根目录 |
| `uefi` | 是否使用 UEFI |
| `to_bin` | 是否把 ELF 转为裸二进制 |
| `rootfs_write_policy` | tests/system 只能省略或设为 `"discard"`；`"persist"` 会被拒绝 |
| `shell_check_steps` | plain/C/sh/python case 的有序 guest 命令；首步必须有 `shell_prefix`，后续可继承 |
| `test_commands` | grouped case 的 guest 命令列表；不能与 `shell_check_steps` 同时使用 |
| `shell_check_steps[].success_regex` | 当前步骤的成功条件；顶层不支持 `success_regex` |
| `fail_regex` | 任一匹配即 FAIL |
| `timeout` | 超时时间，单位秒 |

需要实际按键等宿主输入时，`qmp_steps` 在客户机打印 `ready_regex` 后发送声明的
QMP 命令，再继续等待原有成功判定。`prepare_configured_checks()` 沿用一个 QEMU
和串口监视器，输入等待、命令回复和最终结果共用原 `timeout`；QMP 错误、提前断开、
取消或超时都会失败。`subcase` 指向分组中的真实子用例名，未知名字在启动前拒绝；
定向运行其他子用例时不执行该输入，也不等待其标记。此配置不能与
`shell_check_groups` 的独立成员预算混用。交互只配合客户机自行启动、由被动
`shell_check_steps` 等待结果的用例；主动发送命令或单步超时的配置会在启动前拒绝。

例如输入用例先输出准备标记，宿主才投递按键；测试仍须通过 `read` 验证真实事件，
不能把 QMP 命令返回成功当作功能通过：

```toml
[[qmp_steps]]
subcase = "my-input-test"
ready_regex = '(?m)^INPUT_READY\s*$'

[[qmp_steps.commands]]
execute = "input-send-event"
arguments = { events = [{ type = "key", data = { down = true, key = { type = "qcode", data = "f10" } } }] }
```

输入交互使用调用方这次 QEMU 的 Unix socket，回复按请求编号匹配并有消息大小上限。
已有 `fail_regex` 在等待输入和最终结果期间继续生效；未配置输入时沿用原运行路径。

示例：

```toml
args = [
    "-nographic", "-cpu", "rv64",
    "-device", "nvme,drive=disk0,serial=tgoskits,max_ioqpairs=64,msix_qsize=65",
    "-drive", "id=disk0,if=none,format=raw,file=${workspace}/target/axbuild/rootfs/rootfs-riscv64-alpine.img",
    "-device", "virtio-net-pci,netdev=net0",
    "-netdev", "user,id=net0",
]
uefi = false
to_bin = true
fail_regex = ['(?i)\bpanic(?:ked)?\b']
timeout = 15

[[shell_check_steps]]
shell_prefix = "root@starry:"
shell_cmd = "pwd && echo 'All tests passed!'"
success_regex = ["(?m)^All tests passed!\\s*$"]
```

## C 用例

普通 C case：

```text
<case>/
  qemu-<arch>.toml
  c/
    CMakeLists.txt
    prebuild.sh        # 可选
    src/
      main.c
```

`CMakeLists.txt` 至少应安装可执行文件：

```cmake
cmake_minimum_required(VERSION 3.20)
project(mytest C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(mytest src/main.c)
target_compile_options(mytest PRIVATE -Wall -Wextra -Werror)

install(TARGETS mytest RUNTIME DESTINATION usr/bin)
```

如果该 C case 是 `qemu/system` 的子测例，安装目录必须改成
`usr/bin/starry-test-suit`。

QEMU 的 C 工程若依赖用例目录外的文件，可添加 `c/prepare-host.sh`。有根 CMake
工程的 grouped 用例把脚本放在根 `CMakeLists.txt` 旁，例如 `system/prepare-host.sh`。
axbuild 每次查询 rootfs 缓存前，都会在脚本所在目录用宿主机的 `sh` 执行它，并传入
`AX_ARCH`、`AX_TARGET` 和本次运行独占的绝对路径 `AXBUILD_HOST_ASSETS`。

脚本只向 `AXBUILD_HOST_ASSETS` 写入确定性的构建输入，CMake 通过同名变量读取这些
副本，不再直接引用外部源文件。该目录既是构建输入，也是缓存散列的唯一输入来源：
axbuild 只按其中的相对路径、内容和权限计算缓存键，不额外维护第二套公共输入键。
例如 `system` 和 `e1000/system` 的 `prepare-host.sh` 会把共享的
`cmake/starry_arch_filter.cmake`、其依赖的 `cmake/arch_skip.c`、
`cmake/starry_system_test_runner.cmake` 以及 `runner/`、`include/` 下的共享文件复制到
`AXBUILD_HOST_ASSETS` 的 `cmake/`、`runner/` 和 `include/` 目录，工程通过
`${AXBUILD_HOST_ASSETS}` 读取。用例目录不变而任一公共输入
文件的相对路径或内容变化都会使缓存失效。脚本失败、未产出普通文件或包含符号链接等
特殊文件时，准备失败，不复用或发布镜像。运行结束或准备失败时自动清理该目录。

如果需要在 staging rootfs 中安装额外包，可添加 `c/prebuild.sh`：

```sh
#!/bin/sh
set -eu

apk add zlib-dev
```

`prebuild.sh` 在目标 Alpine 环境中执行；宿主无 qemu-user 时由 axbuild 使用对应的
qemu-system 和 rootfs 内核。可用环境变量包括：

- `STARRY_STAGING_ROOT`
- `STARRY_CASE_DIR`
- `STARRY_CASE_C_DIR`
- `STARRY_CASE_WORK_DIR`
- `STARRY_CASE_BUILD_DIR`
- `STARRY_CASE_OVERLAY_DIR`

xtask 对 CMake configure、build 和 install 的成功输出默认静默，只保留对应阶段耗时。
任一阶段失败时会回放完整命令、stdout、stderr、退出状态和阶段上下文。`prebuild.sh`
以及 QEMU/guest 输出仍然实时显示，不能依赖成功路径的 CMake 输出作为测试判定标记。

## Grouped 用例

当多个 guest 程序可以共用同一次 Starry 启动时，使用 grouped case：

```text
<case>/
  qemu-<arch>.toml
  <subcase-a>/c/CMakeLists.txt
  <subcase-b>/c/CMakeLists.txt
```

公开ID `qemu/system` 是特殊的大型 system grouped case：`system/CMakeLists.txt` 是唯一
configure 入口，自动 `add_subdirectory()` 各个 subcase；每个 subcase 直接在目录根放
`CMakeLists.txt` 和 `src/`。如果所有 system subcase 需要共享 rootfs 准备步骤，把脚本
放在 `system/prebuild.sh`，不要给单个 subcase 增加 `prebuild.sh`。

调试单个 system subcase 时，不需要新增 CLI 参数，直接复用 `-c/--test-case`：

```bash
cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/rt_sigprocmask01
cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/futex_wake02
```

这会继续使用 `qemu/system/qemu-<arch>.toml`，但只配置、编译和注入指定 subcase
目录。若父配置声明 `[[grouped_qemu_profiles]]`，`qemu_profiles::expand()` 按
`subcase_prefix` 将匹配项放入独立 QEMU 启动，使用 `config` 指定的同目录配置；
`name` 用于独立日志和工作目录。各 profile 不能重名或匹配同一子用例，不能匹配空集，
其配置必须声明 `test_commands`；未匹配项仍使用父配置执行。定向选择也经过同一分组，
不会额外启动未选择的子用例。AArch64 的 `perf-*` 因此独立使用 icount，普通 system
测试保留 MTTCG；两组都由原有 CI suite 命令运行，不需要复制测试源码或增大超时。

在 `qemu-<arch>.toml` 中使用 `test_commands`：

```toml
test_commands = [
    "/usr/bin/test-a",
    "/usr/bin/test-b",
]
fail_regex = ['(?i)\bpanic(?:ked)?\b', '(?m)^STARRY_GROUPED_TEST_FAILED:']
```

普通（非 `qemu/system`）grouped case 的运行器会稳定排序子目录、构建 C subcase，并注入 grouped runner 支持文件。每个命令执行前后都会打印带 `step=当前/总数`、`epoch=`、`status=` 和 `command=` 的标记，例如：

```text
STARRY_GROUPED_TEST_BEGIN: step=1/2 epoch=... command=/usr/bin/test-a
STARRY_GROUPED_TEST_PASSED: step=1/2 epoch=... status=0 command=/usr/bin/test-a
```

如果 grouped case 超时，CI 日志中最后一个 `STARRY_GROUPED_TEST_BEGIN` 通常就是卡住的子命令。
`qemu/system` 使用独立的 `starry-run-system-tests`，日志标记为
`STARRY_SYSTEM_TEST_BEGIN/PASSED/FAILED`，但仍只在全部 binary 通过后打印既有的
`STARRY_GROUPED_TESTS_PASSED`，失败时仍打印 `STARRY_GROUPED_TEST_FAILED`。
共享 runner 默认限制每个 binary 最多运行 120 秒；同步写入密集型的
`test-ext4-inode-unique` 通过显式名称表取得 240 秒预算。
慢用例例外必须保留在共享 runner 中并通过运行器功能验证，不能放宽所有
binary 的默认预算。TOML `timeout` 约束整个 QEMU case，不替代上述单 binary 超时。
单 binary 超时后的 PID namespace 清理另有 30 秒硬上限；清理失败必须打印
`STARRY_SYSTEM_TEST_CLEANUP_TIMEOUT` 并立即中止 suite，不能继续运行下一个 binary，也不能
阻塞到外层 QEMU timeout。隔离回归会让持锁后代停在 raw pipe wait，确保 namespace SIGKILL
路径确实强制唤醒并回收这类任务。
目前 grouped Rust subcase 还不支持。

## Shell 和 Python 用例

Shell case 使用 `sh/`：

```text
<case>/
  qemu-<arch>.toml
  sh/
    my-test.sh
```

Python case 使用 `python/`：

```text
<case>/
  qemu-<arch>.toml
  python/
    test_hello.py
```

Python pipeline 会自动在 staging rootfs 中安装 `python3`，再把 `.py` 文件复制到 `/usr/bin/`。

## Board 用例

Board 用例目录结构：

```text
<build_wrapper>/
  build-<target>.toml
  <case>/
    board-<board>.toml
```

`board-<board>.toml` 是板测运行配置。发现 board case 后，xtask 默认从
`starry/config/presets/` 中的同名静态预设取得 target。如果当前 build wrapper 下存在匹配的
`build-<target>.toml`，则优先使用 tests/system 中的构建配置。发现时读取的 typed 输入随分组传到构建阶段，不因需要 target 而重新读文件。

板测需要在运行时下载 case 资产时，可在 typed TOML 配置中声明相对于
`board-<board>.toml` 所在目录的文件：

```toml
session_files = [
  "network-bench.sh",
  "tools/network/probe.sh",
]
```

路径会在分配板卡前完成规范化和边界检查；绝对路径、`..`、符号链接逃逸、重复路径
和缺失文件都会被拒绝。上传后路径保持不变，不支持 alias 或上传时改名。

步骤内的 `shell_cmd` 可使用下列只在活动 board session 内展开的变量：

- `${boardServerIp}`：板端可访问的 ostool-server 地址。
- `${boardServerHttpBaseUrl}`：板端可访问的 session HTTP 基础 URL。
- `${sessionFile:<relative-path>}`：对应共享文件的完整下载 URL。

普通 shell 变量（例如 `${HOME}`）保持原样。未解析的 session 保留变量会在上板运行
前报错；无论上传、展开还是运行失败，xtask 都会释放 session。

板测需要交叉编译并共享 C 程序时，在 case 下增加 `c/CMakeLists.txt`：

```text
<case>/
  board-<board>.toml
  c/
    CMakeLists.txt
    prebuild.sh        # 可选
    src/
```

xtask 复用 QEMU C case 的 musl staging 和 CMake 工具链，但不会把产物注入 rootfs。
每次运行会创建并清空独立目录：

```text
target/<target>/board-cases/<case>/runs/<run-id>/upload/
```

CMake `install()` 到该 upload root 的所有普通文件都会按原相对路径自动上传，因此构建
产物不需要再写入 `session_files`。例如 `install(... DESTINATION bin)` 对应
`${sessionFile:bin/<program>}`。板端下载、赋权和执行仍必须显式写在
`shell_check_steps` 中；ostool 不会自动执行上传的程序。upload root 为空、包含符号链接，
或者手写 `session_files` 与 CMake install 产物同路径时会在分配板卡前报错。

位于 `apps/starry/<app>/` 的重型板测仍应保留在 app 目录，不要为了复用共享文件能力
迁入 tests/system。app 下存在 `rust/Cargo.toml` 时，`starry app board` 会复用同一套
musl 交叉编译流水线，把静态程序安装到每次运行独立的
`target/<target>/board-cases/app/<app>/runs/<run-id>/upload/usr/bin/`，并作为 session
文件上传。`init.sh` 通过 `${sessionFile:usr/bin/<program>}` 显式下载、赋权和执行；
该流程不通过 SSH，也不把程序预装到持久 rootfs。

若 Starry 尚无对应板卡网卡驱动，可给 `starry app board` 增加
`--linux-stage`。xtask 会完成同一 app 资产构建，在 `board connect` 的默认 Linux
会话中上传资产并打印 board-visible HTTP URL，而不启动 Starry 内核。操作者应在该
Linux 会话中下载并验证资产，写入 Starry 可见的持久 rootfs 路径并执行 `sync`；
退出会话释放 lease 后，再运行不带 `--linux-stage` 的正常 Starry 板测。这个流程只
改变二进制交付位置，Linux 与 Starry 必须执行同一资产；不得以另一个 shell workload
复用成功标记。

App 的 `board-<name>.toml` 默认复用
Starry 的同名 Rust 静态预设作为内核配置；只有 app 目录存在
精确的 `build-<target>.toml` 时才覆盖。多个同架构板卡需要不同 SoC feature 时应
省略共享覆盖，避免把某块板的 CPU、MMU 或控制器 feature 注入另一块板。

运行示例：

```bash
cargo xtask starry test board --board orangepi-5-plus --test-case exec-cache,native-hardware-smoke,native-network-smoke,pwm-sysfs,rknpu-resources
cargo xtask starry test board -c native-hardware-smoke --board orangepi-5-plus
cargo xtask benchmark --os starry --test network-throughput \
  --board-type OrangePi-5-Plus \
  --board-config board-orangepi-5-plus.toml
```

`native-hardware-smoke` 在一次启动中依次验证启动、PCIe、USB2、PWM 和 NPU。
`native-network-smoke` 在专用 TCP 3000 端口执行短时双向 HTTP 流式传输，随后在
`eth1` 上验证 rtnetlink 地址增删，适合作为 CI 连通性检查。AKA Wi-Fi 的
`wifi-network-smoke` 在取得 DHCP 地址后执行同样的双向传输。AKA 板端只有
`wget` 时，测试会从本次 session 下载包含 `curl` 及其 musl 依赖的归档，再运行
`upload-source` 和双向传输；无需预装 iperf 或 curl。

nightly 性能用例在 `tests/benchmarks/starry/network-throughput` 提供完整 HTTP 吞吐测试，
通过上面的 `cargo xtask benchmark --os starry --test network-throughput` 命令启动板测。
应用同时提供 OrangePi 与 AKA 配置；上面的示例显式选择 OrangePi，其他板卡通过
`--board-config` 覆盖。board 配置步骤内的 `shell_cmd`
通过活动 session 的 `${boardServerIp}` 和 `${sessionFile:bootstrap.sh}` 提供地址；
app 的 `init.sh` 追加到该步骤中，下载 bootstrap、测试脚本和辅助程序后运行，
不依赖固定网卡、固定 IP、固定网段或额外的板测启动脚本。

`common/network` 的 `upload-source.c` 以 128 KiB 固定块生成零数据，
按单调时钟运行指定时长，不落盘；CMake 将其编译并把脚本安装到每次运行的 session
upload root。AKA 板测的 CMake 同时从 staging root 打包 curl 的目标 ELF 依赖。
板端从 `${sessionFile:bin/...}` 和 `${sessionFile:share/curl-bundle.tar.gz}` 下载资产，使用 `${boardServerIp}:3000`
访问 ostool-server 的网络测试服务。管理 API 仍使用 2999；该测试是 HTTP 协议，
不兼容 iperf2/iperf3。

每次 smoke 先用 `POST /v1/tests` 获取独立的测试 ID，然后并行运行
`PUT /v1/tests/{id}/upload` 和 `GET /v1/tests/{id}/download?duration_secs=N`。
脚本每秒查询 `GET /v1/tests/{id}`，按上传和下载的字节数分别检查进展，预热后
任一方向连续三次查询没有进展，或预热后未观察到该方向进展即失败。
OrangePi 运行 4 秒、预热 1 秒；AKA Wi-Fi
运行 22 秒、预热 2 秒。只有两个 curl 命令均成功、两方向状态均为 `completed`、
字节数大于零且服务端耗时覆盖预期时长才打印通过标记。网络或服务端错误会失败；
结果与测试 ID 同时输出，便于按服务端记录排查。专用端口默认最多允许 64 个
活动测试；容量满时创建请求返回 429，smoke 会失败而不是误报通过。

完整吞吐矩阵位于 `tests/benchmarks/starry/network-throughput`。上面的命令仅测量 StarryOS，
与 Linux 对比时按[网络基准说明](../../../tests/benchmarks/starry/network-throughput/README.md)分别运行两端。
它覆盖单流上传、单流下载、单流双向、2/4/8 流上传和 4 流下载，每场景三轮并取中位数。上传使用同一
`upload-source`，下载由服务端流式生成。板端用 `curl` 与服务端的状态字节计数
计算 Mbps；这是 HTTP 流式吞吐指标，不能和旧 iperf3 报告直接比较。

可在 runner 上检查服务：

```bash
curl -fsS http://10.3.10.194:3000/healthz
curl -fsS -X POST http://10.3.10.194:3000/v1/tests
```

测试要求 `ostool-server` 0.8.0 或更新版本，并启用网络测试服务。该端口在 TOML 中
可配置，默认 3000。若服务器更改端口，
需同时更新板卡脚本中的 URL。无需重启或更改独立的 iperf2 服务；迁移后的
TGOSKits 测试不再调用它。

ROCK 4D 使用板卡服务名称 `Rock-4D`、仓库内的 RK3576 DTB 和 1,500,000 baud
串口。维护的单核启动回归命令为：

```bash
cargo xtask starry test board -c boot --board rock-4d -b Rock-4D
```

已验证的 8 核启动命令为：

```bash
cargo xtask starry board \
  --preset rock-4d \
  --smp 8 \
  --board-config platforms/axplat-dyn/boards/rock-4d/starry/rock-4d-board.toml \
  -b Rock-4D
```

两条路径都必须进入 `root@starry:~#` 并打印独立的
`STARRY_ROCK4D_BOOT_OK` 成功行。RK3576 的固件、PSCI、CPU 拓扑和 CRU/PMU
检查点见 `.claude/skills/arch-platform-porting/references/boot-debugging.md`。

`board-aka-00-sg2002/usb2-libuvc-init` 提供静态交叉编译固定版本上游 libuvc 的
C 资产和 `board-aka-00-sg2002.toml.disabled` 配置模板。AKA-00-SG2002 当前没有
Starry 网络设备，无法从 session HTTP URL 下载程序，因此该模板不会被 board
discovery 或 CI 启用。后续网络可用时移除 `.disabled` 后缀；其
对应步骤的 `shell_cmd` 会使用 `wget` 下载程序，并只验证 `uvc_init` / `uvc_exit`，不枚举
摄像头、不采集帧，也不验证 DWC2 isochronous 传输。

## 运行命令

```bash
# QEMU
cargo xtask starry test qemu --arch riscv64
cargo xtask starry test qemu --target riscv64gc-unknown-none-elf
cargo xtask starry test qemu --arch x86_64 -c qemu/system
cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/rt_sigprocmask01

# 列出发现的用例
cargo xtask starry test qemu -l
cargo xtask starry test board -l

# board
cargo xtask starry test board --board orangepi-5-plus --test-case exec-cache,native-hardware-smoke,native-network-smoke,pwm-sysfs,rknpu-resources
cargo xtask starry test board -c native-hardware-smoke --board orangepi-5-plus

# 迁出的 heavy app
cargo xtask starry app qemu -t stress/git --arch riscv64
cargo xtask starry app qemu -t k230-qemu/qemu-k230/kpu-smoke --arch riscv64
```

## kexec 验证

AArch64 和 RISC-V64 的 `qemu/kexec-abi` 与 `qemu/kexec-two-hop` 都使用单核 `virt` 和一个 NVMe 根盘。
每次启动前，`qemu_preflight` 调用 [`verify_host.py`](qemu/verify_host.py)，检查根盘注入后的实际参数，包括
`snapshot=on`、`-no-reboot`、CPU 拓扑、设备及控制通道。即使根文件系统缓存命中也要检查。
通过 `cargo xtask` 的私有前台服务运行，不要指定外部 `OSTOOL_SERVICE_DIR`，否则服务无法继承本次核验的工具路径。

宿主必须是 Linux。Nix 按 [`qemu-nix.lock.json`](qemu/qemu-nix.lock.json) 核对包装程序、实际模拟器和 RISC-V 固件摘要。
未安装该固定输出时，仓库容器必须通过 [`check-qemu.sh --require-warm-handoff`](../../../tools/containers/check-qemu.sh)
的安装收据和热切换能力检查；RISC-V 的 `-bios` 绑定同一软件包的 OpenSBI。只有版本横幅一致不能通过检查。
CI Configuration 通过 `test_ci_*.py` 发现宿主负向回归，可在仓库根目录单独运行：

```bash
python3 -m unittest discover -s tools/ci -p 'test_ci_starry_qemu_host.py' -v
```

客户机测试按实际启动条件分开。ABI 用例需要登录 shell；两跳程序独占 PID 1 并替换内核；拒绝用例需要不同的设备拓扑。
单独复现时使用 `cargo xtask starry test qemu --arch <arch> -c qemu/kexec-two-hop`，也可替换为其他公开用例 ID。

- `qemu/kexec-abi` 检查直接系统调用的错误顺序、标志组合、已装入镜像的保留和命名空间权限。
- `qemu/kexec-unsupported` 在 AArch64 增加驱动会绑定的 `virtio-net-pci`。RISC-V64 只在已核验的单核 PLIC 配置末尾增加 `pci-testdev`，用未绑定的 PCI 端点检验只查驱动列表会漏掉的设备。`--unbound-pci` 预检要求该端点存在，正向配置仍拒绝它。
- `qemu/kexec-its` 在 AArch64 启用 GICv3 ITS。该用例与上述两个额外设备场景均要求装入返回 `EOPNOTSUPP`，卸载仍可用。
- `qemu/kexec-two-hop` 在同一 QEMU 进程内执行 A → B → C。两个目标都必须在 `runtime_handoff_devices_stopped` 后从对应架构的热入口启动，输出各自的编译日志级别和非零的 `kexec admitted`，然后干净挂载 ext4。`Mount(Succeeded)` 不能抵消 `Recovery(Required)`。非零接纳量不等于旧页已再次分配。

[`c/prepare-host.sh`](qemu/standard/kexec-two-hop/c/prepare-host.sh) 从标准配置构建 `axplat-dyn-starry` 的 `starry`，
在 Cargo 目标目录下按 `AX_TARGET` 隔离编译缓存，避免覆盖冷启动内核 A。构建配置、B（Debug）、C（Trace）的不同 ELF 和首跳归档写入
`AXBUILD_HOST_ASSETS`，在根文件系统缓存查询前参与摘要。目标使用 `Someboot` 的 `PT_NOTE` 声明热入口，不能用 Linux Image、PE 或普通 ELF 替代。

B 解包首跳归档，在 NVMe 上核对迁移的 `/boot/config`，再保持共享可写映射发起第二跳。C 必须收到空命令行，
不得再次领取归档；即使旧文件还在盘上，第二跳出现归档处理日志也判失败。只有 C 核对映射写入的内容、完成新的 NVMe 读写并输出
`KEXEC_SECOND_HOP_OK` 才算通过。

## 维护注意事项

- 只为实际验证通过的架构添加 `qemu-<arch>.toml`。
- `qemu` 的并发度由 build config 决定；不要只改 QEMU `-smp` 而忘记构建配置。
- `shell_check_steps` 和 `test_commands` 不能同时使用。
- 一个 case 只能定义一种 pipeline；不要同时放 `c/`、`sh/`、`python/` 或 `test_commands`。
- 非 grouped case 的步骤级 `success_regex` 选择稳定且唯一的成功行；grouped case 使用 axbuild 生成的统一成功正则。
- `fail_regex` 保持精确，避免匹配正常输出如 `failed: 0`。
- 不要在同一个工作区并行运行多个 `cargo xtask starry test qemu`，rootfs 和生成配置可能互相影响。
- heavy app 不应放回 `tests/system/starry`；迁出到 `apps/starry` 后在相应的 `app.toml` 声明 `automatic = false`，需要时用显式 `--app` 运行。

`qemu/host-initramfs-switch-root` 的早期 `/init` 直接挂载 NVMe Ext4、移动 `/dev`、执行 `pivot_root(".", ".")` 和 `umount2(MNT_DETACH)`，读取磁盘根版本文件后再 exec 磁盘 `/sbin/init`；各步骤失败打印 errno 并令测试失败。

### OpenRC合批的成员时限

OpenRC运行配置中的`[[shell_check_groups]]`按`step_count`界定原GICv2、TTY和OpenRC步骤边界。TTY总预算300秒，OpenRC的服务检查、终端重拉起和停止三步共用180秒；ARM首部GICv2预算120秒。成员截止同时受整组480秒（ARM600秒）约束，不给每个OpenRC步骤重新发放180秒。原步骤、成功标记和一次宿主启动保持。
