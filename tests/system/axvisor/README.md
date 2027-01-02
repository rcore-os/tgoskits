# AxVisor 测试

常规整套使用 `cargo xtask test qemu --os axvisor --arch aarch64`，加 `--plan` 先看启动批次；板测改用 `cargo xtask test board --os axvisor --board <板型>`。接入和迁移见[测试基础设施](../../../docs/docs/build/test_infra.md)。以下 OS 专用命令用于兼容原有筛选及专项参数。

`qemu/`与`board/`直接承接自动化功能测试；交互演示与手动启动配置位于 `apps/suite/axvisor`。目录整理和共享启动不改变原测试步骤、断言、压力参数及未登记项目的状态。

## 目录与启动边界

```text
axvisor/
├── qemu/
│   ├── aarch64/<启动组>/
│   ├── riscv64/<启动组>/
│   ├── loongarch64/<启动组>/
│   ├── common/web-ui/                  仅QEMU跨架构共享的原Web实现
│   └── x86_64/
│       ├── vmx/<启动组>/
│       ├── svm/<启动组>/
│       └── common/guests/              两个后端实际共用的客机配置
└── board/<板型>/<启动组>/
```

一份完整运行配置包含启动参数和本项检查；显式 `boot-group.toml` 可将多份兼容配置组织为一次宿主启动。功能目录、共用资源和客机文件不增加启动。QEMU 内的 VM 创建/停止是检查内容，不等于重新启动 QEMU。未引用的文件不会因位于功能目录中就自动执行。

每个启动组的文件职责：

| 文件 | 作用 |
| --- | --- |
| `build-<target>[-variant].toml` | AxVisor构建配置及原`vm_configs`，文件命名保持原契约 |
| `qemu-<arch>[-variant].toml` | QEMU机器、启动参数、本项预算及检查 |
| `board-<board>.toml` | 板型、启动与连接参数、预算及本项检查 |
| `boot-group.toml` | 已有共享启动组的 ID、完整成员路径、顺序和整组 timeout |
| `tests/<准备>.toml` | 需要共享的准备/恢复步骤及其预算；不是功能测试 |
| `<功能>/*.py`等 | 原测试实现；跨组真实共用的实现只保留一份 |
| `guest.toml` | 单个客机的内核、vCPU、内存与设备，内部ID/name保持 |
| `guests/<角色>/guest.toml` | 多客机或多变体的配置；同类多个实例用不同角色目录 |
| `host-initramfs.toml` | 原客机包、BusyBox与固件准备输入，和客户机配置不同 |

测试自有的启动客机配置统一叫`guest.toml`。复用的客户机配置统一位于 `platforms/axplat-dyn/boards/<board>/axvisor/guests/`；动态生成的24客机配置及`sh/pool-*.toml`测试输入保持原文件名，避免改变原测试命令/断言。`starry-guest-build.toml`是构建配方，不改成客机配置名。

## 唯一执行入口

单项测试恢复为完整 `qemu-*.toml` 或 `board-*.toml`：启动参数和 `[[shell_check_steps]]` / `[host_http_probe]` 放在一起。`[axbuild].id` 固定公开选择名称；单成员入口的 `aliases` 仅保留迁移前的成员名，现有命令继续有效。

六个已有多成员 QEMU 组在各自目录维护 `boot-group.toml`，例如 `qemu/aarch64/http-control-plane/boot-group.toml`：

```toml
id = "qemu/aarch64/http-control-plane"
timeout = 780
cases = [
    "browser-console/qemu-aarch64.toml", # 浏览器控制台
    "control-plane/qemu-aarch64.toml",   # HTTP 客户机生命周期
]
```

路径相对清单目录；每个成员都是完整运行配置。选择组 ID 或同组多个成员时，工具校验所有成员的启动字段、构建配置和 sidecar，生成一次启动输入，再按清单顺序执行选中检查；不兼容就报错，不自动退回多次启动。CI 只声明目标和资源组，不另存成员清单，也不新增合并开关。普通未分组配置仍独立运行，组目录中确需独立的文件必须显式写 `[axbuild] standalone = true`，避免漏登记。

`host-initramfs.toml`、`guest-builds.toml` 按完整运行文件所在目录读取。多成员各保留与组目录等价的 sidecar，不能依靠父目录隐式继承。`memory-web` 的每项均保留 `vm_configs = []`，确保无盘启动。探针 `probe_script`、`asset_dir` 和前置 `requires` 按声明文件目录解析。

外部应用原有 `[axbuild].checks` 仍支持；本目录的 28 个入口已经迁移为 22 个完整单项和 6 个显式组。构建中的 `vm_configs` 项目路径语义保持。

AxVisor适配层的`checks.rs`负责解析、选择与展开本系统的检查定义；共享`execution`层只提供串口、QEMU生命周期和截止时间执行能力，不识别`host_http_probe`等专用字段。外部QEMU检查组的纯串口、纯HTTP及混合执行统一保留成员边界，ostool继续负责QEMU进程与整组超时，不修改ostool。全部成员和前置完成、QEMU退出及串口排空均成功才通过。

每个成员从进入执行起只建立一次总截止时间，等待HTTP就绪、串口提示符、发送命令和探针结果都消耗同一预算，并受整组截止时间限制；步骤自己的上限只能进一步收紧。串口按接收时间判断成功标记，不接受迟到标记，也不误拒及时收到但晚处理的缓存。只有失败规则的命令步骤仍观察到返回提示符并检查错误。

同一次启动的HTTP成员必须使用相同的`guest_port`和`nic_model`，不兼容配置在启动前明确报错；脚本、夹具目录、环境及请求预算仍由各成员保留。串口socket以wait=on从开机捕获，HTTP期间及退出排空继续监控失败。有序成员执行当前需要Unix串口socket，其他宿主明确报不支持；本次内联的 QEMU 单项仍保留一个有序检查节点，延续原计时和串口判定。自动检查使用`axvisor test`，手动Web交互使用`apps/suite/axvisor/qemu/aarch64`内的hostfwd配置，不把只启动QEMU当作测试通过。

## 如何看已登记测试

```sh
cargo xtask axvisor test qemu --arch aarch64 --list
cargo xtask axvisor test qemu --arch x86_64 --list
cargo xtask axvisor test board --list
cargo xtask axvisor app qemu --app-root apps/suite/axvisor --group qemu --arch aarch64 --list
```

`--list`表示可以发现的启动组，不表示进入CI或已经通过。自动范围以`.github/ci/checks/axvisor.toml`为准；夜间由`axvisor-nightly.toml`选择`apps/axvisor`应用与`qemu/aarch64/ivshmem-mesh`用例，性能仍由`benchmarks.toml`选择原入口。

| normal QEMU | 启动组总数 | 主CI启动组 |
| --- | ---: | ---: |
| AArch64 | 9 | 8 |
| RISC-V | 1 | 1 |
| LoongArch | 1 | 1 |
| Intel VMX | 3 | 3 |
| AMD SVM | 2 | 2 |
| 合计 | 16 | 15 |

AArch64 `memory-web`以一次SMP1无盘启动承接原`qemu-host-initramfs`及`web-ui-diskless`两项检查；原90秒日志期限和180秒probe预算保留，整组270秒。`--test-case qemu/aarch64/memory-web`执行整组；追加`/memory-root`或`/dashboard`可单独选择其中一项，同时选择两项仍只启动一次。具体分组、单项命令和不能合并的边界见[qemu/README.md](qemu/README.md)。

AArch64 `ivshmem-mesh` 让 99 台 ArceOS 客户机通过 ivshmem 完成 Message V1 全互联；`ivshmem-mix` 覆盖 ArceOS、Linux、Starry 和 Zephyr 四端协议，后三端从既有 `qemu-aarch64` managed image bundle 的 `ivshmem-mix/` 子树启动；`ivshmem-smoke` 从当前 checkout 构建 publisher 和 subscriber，验证双端 48 字节消息交换。`ivshmem-mesh` 证明 99 台规模下的全互联压力，协议与适配器正确性由 `ivshmem-mix` 的四端组合和 `ivshmem-smoke` 的源码双端证明，mesh 不替代这两项。各项的完整边界和运行输入见[qemu/README.md](qemu/README.md)。

当前 AArch64 HTTP control-plane、`ivshmem-mix` 和 `ivshmem-smoke` 同属主 CI 的 `test-axvisor-aarch64-qemu-smoke-axtest` 合并作业；`ivshmem-mesh` 改由夜间清单 `axvisor-nightly.toml` 的 `test-axvisor-aarch64-qemu-ivshmem-mesh` 作业运行，仍可用 `cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/ivshmem-mesh` 手动执行。RISC-V `smoke/smp-ipi` 和 `manual` 下的两个三 ArceOS 控制台变体仍保持手动。

板卡保留13个normal入口，其中8个进入主CI：OrangePi的三客机、两个单客机机器人、两个UART6双客机，以及ASUS、ROC、Phytium各一项。其余普通Linux/Starry启动、24客机网络、Rock4D、RDK-S100保持原未登记状态。两个perf30变体与virtcpufreq模板已整合到`apps/suite/axvisor/board/orangepi-5-plus/robot-linux-perf30`，不再由本目录发现，也未新增自动登记。`board --list`另兼容展示3个性能目录入口，不应将它们重复计入本目录CI。

## 使用和维护

```sh
cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/general/shell-and-block,qemu/aarch64/memory-web
cargo xtask axvisor test board --board orangepi-5-plus --test-case triple-guest-functional
# 外部项目可以显式提供自己的套件根，包含所选分组，不要求TGOSKits目录布局：
cargo xtask axvisor test qemu --test-root /path/to/suite --test-group custom --arch aarch64 --list
```

新增测试先检查已有启动组。环境兼容且能保留全部检查、压力、初始状态和资源恢复时，追加功能定义与引用，复用启动；所需features可取兼容并集，不能使用`all-features`或破坏“某能力未启用”的负向条件。不同架构、VMX/SVM、GIC版本、根文件系统和互斥资源不能仅凭文件名相近就合并。

确需新启动时创建独立组，说明无法共用的具体条件。每次记录逻辑检查、组和实际启动数；合批做原独立/同启对照，以及首/中/末失败、超时和提前结束验证。未选中的检查不能因feature联动而执行。

删除/移动时更新运行引用、客户机/打包/夹具路径、CI选择及文档；共享文件先查所有消费者。不得以目录整理为理由删掉检查或降低负载。本轮不评估测试必要性或重叠步骤。

axbuild是独立宿主库，测试成员、目录策略和完成条件属于这些显式数据。不得将本树编译进工具，或让目标构建包含工具私有源码。改动后完成受影响行为验证，以及`python3 tools/ci/check_axbuild_independence.py`独立制品/外部消费者检查；生成配置和日志使用被忽略的输出目录。

## 公共资源归属

QEMU专用共享资源放`qemu/common`；跨板型共享放`board/common`；仅在QEMU与板卡实际共同使用时建立`common`。没有消费者就不创建空common。架构/板型专用入口留在对应功能目录，手动配置留`apps/suite/axvisor`。

当前`qemu/common/web-ui/http_probe.py`由ARM general及memory-web的dashboard检查执行，并被VMX web-ui入口导入。VMX入口位于`qemu/x86_64/vmx/web-ui/dashboard/default_guest_probe.py`，其asset_dir显式声明公共辅助目录，同时用于运行时导入和CI共享变更路由。手动demo配方与hostfwd位于`apps/suite/axvisor/qemu/aarch64/web-ui-demo`；API与三客机演示同属apps/suite，使用直接QEMU命令交互，不作为自动测试通过。详见[手动QEMU场景](../../../apps/suite/axvisor/qemu/aarch64/README.md)。

### 检查文件的组织

功能测试使用完整运行文件，名称按机器人、网络、设备等实际用途；`smoke` 仅表示启动探针。共享准备保留 `tests/<准备>.toml`，脚本和夹具保留原功能目录，不为单项再拆一份检查配置。新增共享启动成员需要手写进现有清单，并通过启动兼容检查，不按目录或名称自动合并。

## 单项选择与共享启动

`--test-case`选择测试，可传检查文件名，也可用`<启动组路径>/<检查文件名>`限定；`<启动组路径>`选择整组，不传则执行所选环境下的全部检查。未知名称或短名对应多个运行配置时明确报错。板卡先用`--board`选择运行配置再匹配测试，QEMU先按架构/target匹配配置。完整文件通过 `[axbuild].id` 保持公开名称，组成员短名取 ID 的末段；单成员迁移保留原成员别名。

```sh
# 原CI机器人：选择板端配置，执行其中一个实际测试
cargo xtask axvisor test board --board orangepi-5-plus --test-case board/orangepi-5-plus/robot/robot-virtual-linux/robot-virtual
# 合批后的两个检查分别诊断，或一起执行
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/memory-web/memory-root
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/memory-web/dashboard
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/memory-web/dashboard,qemu/aarch64/memory-web/memory-root
```

多项选择先合并到对应运行配置，再按 `boot-group.toml` 登记顺序执行，重复选择不会增加执行或启动。命令参数中的先后顺序不改变登记顺序。`--list`展示启动组和可选择的成员；不是运行证明。

准备命令继续放在 `tests/` 中。完整功能配置在 `[axbuild]` 声明相对路径：

```toml
# 本文件同时包含完整启动参数与本项检查。
[axbuild]
id = "qemu/aarch64/general/pool"
requires = ["../tests/reset-guests.toml"]
```

`requires` 先于当前功能执行，同一次启动按规范化文件路径去重；准备文件仍可递归引用其他准备。循环、缺失文件和未知成员都报错。准备不是功能成员，日志单独显示 `prerequisite`，各自保留原 timeout。没有公共准备的单项不强制拆文件。外部应用/benchmark 原检查片段中的 `requires` 语义继续保持。

工具先选择再展开，未选中且不属于前置的检查不执行；任一已选检查或前置失败、超时均使整组失败。修改准备文件时CI路由追踪`requires`至实际消费者。旧`smoke-vmx`、`web-ui-diskless`等名称已移除，使用上面的场景路径与检查名称。

## OrangePi板卡与机器人分区

`board/orangepi-5-plus`保留标准板卡的Linux/Starry启动、三客户机功能和24客户机网络场景；`robot/`单独组织两个单客户机机器人和两个双客户机机器人，专属Zephyr共用配置归`robot/common/`。所有board配置文件名保持，场景路径增加robot这一层。

普通Linux启动场景通过`AXVISOR_GUEST_ASSETS`指定资产根，例如已准备好`/guest/linux/orangepi-5-plus`与initramfs的板卡可显式传`AXVISOR_GUEST_ASSETS=/guest`。该环境变量是资产输入，不应通过改全局配置修复缺失资产。

24客户机的标准board入口通过同目录`guest-builds.toml`自动生成配置并构建每份客户机；`--list`仍不运行准备。大规模网络检查仍为一次启动、24客户机、8核各3个vCPU和原48步，不因修复准备流程改变负载。

运行时宿主initramfs采用内容寻址路径，构建输出以`AXBUILD_GUEST_BUNDLE: `后的JSON发布实际路径与SHA256；跨进程消费者使用这份明确结果，不根据同架构固定文件名或目录mtime猜测最新产物。

OrangePi模拟机器人场景使用`robot/robot-virtual-linux`与`robot/robot-virtual-starry`目录名，`virtual`仅指执行器模拟。三客户机场景的配置直接放在场景根目录：`guest-linux.toml`、`guest-starry.toml`、`guest-zephyr.toml`；不再增加guests或角色子目录层。其他场景不因此强制改名。

原两项控制台检查interleave/atomic-output已迁入[apps/suite](../../../apps/suite/axvisor/qemu/aarch64/console/README.md)，不再由test-suit发现；普通CI保留原25项功能，并接入新主线的PCI memory专项；general整组仍是原五项CI检查。

板卡用例位于 `board/<板型>/`，QEMU 用例位于 `qemu/`。`qemu/profiles/` 只保存无构建包装的模板，不是独立用例。
默认发现仍包含龙芯 `smoke`，且只列出一次。若仓库没有同名分组目录，旧板测命令 `--test-group normal` 只选取 `board/` 下声明了 `[axbuild] legacy_group = "normal"` 的用例，不影响默认或 `--test-group board` 的列表。
外部项目原有命名分组保持不变，平铺自定义根可显式使用 `--test-group .`。应用的命名分组和 SDK 内部 `test/normal` 执行方式目录不受影响。

板卡后端或直接`axvisor qemu`入口只提供整组计时，不能静默忽略更短的成员预算：整组上限已足以约束全部成员时可执行，否则启动前拒绝该配置，要求使用有序QEMU测试/应用入口或保留独立限时板测场景。当前板卡配置仍保留原预算；未声明成员预算的旧应用继续使用其整组预算。
