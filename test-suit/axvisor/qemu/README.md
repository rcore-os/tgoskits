# QEMU 启动组

一个场景目录中的 `build-*.toml` 负责构建；每项完整 `qemu-*.toml` 包含启动配置和自己的检查。已有多成员组使用 `boot-group.toml` 按序列出完整成员路径、稳定 ID 和整组 timeout，执行器据此只启动一次 QEMU。检查脚本和客户机配置放在所属场景；跨架构 Web 探针在 `common/web-ui`，VMX/SVM 共用的客户机配置在 `x86_64/common/guests`。

## 分组与 CI

| 架构 | 启动组 | 组内检查顺序 | 主 CI |
| --- | --- | --- | --- |
| AArch64 | `general` | `shell-and-block` → `pool` → `pool-http` → `dashboard` | 全组，四项 |
| AArch64 | `http-control-plane` | `browser-console` → `control-plane` | 全组，最小web构建 |
| AArch64 | `memory-web` | `memory-root` → `dashboard` | 全组，无盘Memory根 |
| AArch64 | `pci-memory-test` | ECAM发现、BAR2边界、memory decode与写入读回 | 上游新增专项 |
| AArch64 | `ivshmem-mesh` | 99 台 ArceOS 客户机完成 4851 对、9702 个方向的 ivshmem Message V1 全互联 | 夜间作业，一项（主 CI 不含） |
| AArch64 | `ivshmem-mix` | ArceOS、Linux、StarryOS、Zephyr 四端完成 6 对、12 个方向 | 合并作业，managed image |
| AArch64 | `ivshmem-smoke` | 当前 checkout 的 ArceOS publisher/subscriber 完成双向 48 字节消息交换 | 合并作业，源码客户机 |
| RISC-V64 | `smoke` | `shell-and-block` → `smp-ipi` | 只选择 `shell-and-block` |
| LoongArch64 | `smoke` | `shell-and-block` | 全组 |
| Intel VMX | `smoke` | `shell-and-block` | 全组 |
| Intel VMX | `functional` | `direct-acpi` → `mp-fallback` → `ovmf-acpi` → `pci-enumeration` → `pci-block-rw` → `pci-block-ro` | 全组 |
| Intel VMX | `web-ui` | `dashboard` | 全组 |
| AMD SVM | `smoke` | `shell-and-block` | 全组 |
| AMD SVM | `functional` | `direct-acpi` → `ovmf-acpi` → `pci-enumeration` → `pci-block-rw` → `pci-block-ro` | 全组 |

ivshmem 的活跃端到端验收包括主 CI 合并作业 `test-axvisor-aarch64-qemu-smoke-axtest` 中的 managed-image `ivshmem-mix` 和源码双端 `ivshmem-smoke`、夜间作业 `test-axvisor-aarch64-qemu-ivshmem-mesh` 中的 99 台 `ivshmem-mesh`，以及 Orange Pi 实体板上的原生 Zephyr→StarryOS benchmark。主 CI 合并作业通过一条 `cargo xtask` 调用依次选择 HTTP control-plane、`ivshmem-mix` 和 `ivshmem-smoke`；Linux、StarryOS 与 Zephyr 客户机来自既有 `qemu-aarch64` bundle 的 `ivshmem-mix/` 子树，`ivshmem-smoke` 的两个 ArceOS 客户机继续从当前 checkout 构建。`ivshmem-mesh` 证明 99 台规模的全互联压力，协议与适配器正确性仍由主 CI 的 `ivshmem-mix` 与 `ivshmem-smoke` 证明；它由 `axvisor-nightly.toml` 的独立作业运行，并保留同一条手动命令。实体板 benchmark 依赖 tgosimages 构建后手动复制到板卡 `/guest` 的归档，不在 TGOSKits 执行机运行 builder 或 shell 准备。夜间 GICv2/GICv3 检查在 `apps/axvisor` 分别启动。SVM 执行需要 AMD KVM。

## 执行与单项选择

```sh
# 单独诊断 AArch64 shell/block；主 CI 选择下面的完整 general 组。
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/general/shell-and-block

# 四项CI功能共享一次QEMU启动。
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/general

# 夜间作业与手动诊断使用的完整 99 端 ivshmem 全互联。
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mesh

# 四端单项；Linux、StarryOS 和 Zephyr 输入由 managed image 自动准备。
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mix

# 两个源码 ArceOS 客户机；不依赖 managed image。
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-smoke

# VMX 六项共享一次 QEMU 启动。
cargo xtask axvisor test qemu --arch x86_64 \
  --test-case qemu/x86_64/vmx/functional

# 单独诊断其中一项；自动执行其必要准备，不执行其他功能检查。
cargo xtask axvisor test qemu --arch x86_64 \
  --test-case qemu/x86_64/vmx/functional/pci-block-ro
```

同一命令选择同组多个成员，仍按 `boot-group.toml` 声明顺序执行且只启动一次。`requires` 只登记必要准备，不是新增功能；每份准备同一次启动仅执行一次。

CI 作业在 `.github/ci/checks/axvisor.toml` 登记，`ivshmem-mesh` 在 `.github/ci/checks/axvisor-nightly.toml` 登记。`command` 与 `check.suite.cases` 同步选择整组或限定成员。增量路由按实际成员及其依赖选择，同组成员合入一条命令，避免拆成多次启动。

`ivshmem-mix` 使用四个客户机操作系统，共 `C(4,2)=6` 对、`12` 个方向。Linux、StarryOS 和 Zephyr 的 kernel、initramfs 与 runtime DTB 从同一个已发布 `qemu-aarch64` bundle 的 `ivshmem-mix/` 子树取得；本次升级现有 `qemu-aarch64` 发布条目，不依赖独立的 registry image。axbuild 根据 checked-in VM 配置引用自动拉取和校验。ArceOS peer 继续通过现有 `arceos_build_configs` 从当前源码构建。仓库中的 Linux、StarryOS 和 Zephyr 客户机源码是 bundle 的生产输入；修改这些源码仍会选中 AxVisor aarch64 QEMU 检查，但运行前需在 tgosimages 重新生成并发布 bundle。实际路径和本地预发布 registry 覆盖方式见 [ivshmem-mix README](aarch64/ivshmem-mix/README.md)。

`ivshmem-smoke` 单独构建并启动 `arceos-ivshmem-publisher` 与
`arceos-ivshmem-subscriber`，使用两端已有的 `arceos-message-smoke` 入口验证
请求、响应、最终消息和会话关闭。它不读取 `ivshmem-mix/` 子树，因此外部
`qemu-aarch64` 镜像尚未更新时也能证明当前 checkout 的 subscriber 确实被 CI 启动。

Orange Pi 原生 benchmark 的入口与输入说明见 [`ivshmem-benchmark/README.md`](../../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md)。tgosimages 的板卡产物构建器生成同源 Linux 和 Zephyr 归档，准备板卡的 `/guest/ivshmem/benchmark` 后即可运行。 [板卡镜像构建器](https://github.com/rcore-os/tgosimages/blob/main/scripts/apps/ivshmem-board-artifacts.sh)

```sh
cargo xtask axvisor test board \
  --board orangepi-5-plus --test-case ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

## 合批后的状态恢复

- AArch64 `general` 统一4核、8GiB、NVMe和Web UI。块设备客户机VM3/VM4在各自首次退出前sync/umount。
- CLI pool、HTTP pool及dashboard前按显式requires用API回收运行中的客户机；builtin候选不删除。单项选择只执行所需准备，不执行未选功能。
- builtin VM3/VM4 是块设备客户机，VM6 用于 dashboard。CLI pool 的动态 VM5 和 HTTP pool 的动态 VM12/13/14 使用 Linux 内核和只读 Alpine 根盘。HTTP pool 保留三客户机和八个终端槽的耗尽、释放检查。
- 两类pool统一目录`/pool`。HTTP pool先核对已知builtin ID集合，再明确断言动态客户机ID不在builtin中，保证实际从动态池启动。HTTP阶段前清理CLI pool的临时配置并复制原HTTP夹具。
- guest配置直接放general根目录的`guest-*.toml`。各功能子目录存完整运行文件，`tests/`仅保留必要准备；`probes/`实现API检查；`sh/`承载安装到客户机文件系统的夹具。
- RISC-V SMP/IPI 前退出块设备客户机、回收 VM1/VM2，再启动具有原3个 vCPU 和亲和性的 VM3。单选 SMP/IPI 时仍使用组的宿主启动配置，自动启动的 VM1/VM2 会先被回收，不执行它们的块设备检查。
- x86 functional 中客户机 ID 唯一，按成员逐个启动、检查、退出并删除。原启动协议、固件、CPU 亲和性、驱动黑名单及只读/读写配置保持；只读项原有的删除和重建步骤也保留。

## 保留独立启动的原因

- VMX/SVM 依赖不同的硬件虚拟化后端，不能合并。
- x86 NVMe 基础组不能与 passthrough functional 顺序合批：直通客户机启动会按内核契约释放宿主磁盘文件系统，后续成员无法再从 builtin 读取资产。functional 保持无盘宿主。
- `pci-memory-test` 保留上游4核、4GiB、无盘宿主及专用ECAM客户机环境；本次变基只迁移路径，不把它并入8GiB磁盘根general或SMP1的memory-web。
- `ivshmem-mesh` 保留独立宿主启动，因为用例要装载 99 台 ArceOS 客户机，逐台检查它们与其余 98 台的收发和 ACK 会话；不能并入 general 的固定客户机集合。它在夜间清单中作为独立作业运行。
- `ivshmem-mix` 使用包含匹配 Linux 模块和异构工作负载的 managed image，`ivshmem-mesh` 的 ArceOS-only 输入不能替代四端协议与适配器验证。
- `ivshmem-smoke` 验证当前源码构建的两 peer publisher/subscriber，不能并入使用 managed image 的四端 mix，也不能用只运行 publisher 的 99 端 mesh 代替。
- 最小 `web` 的 browser-console 明确要求完整 UI 不存在，不能与 `web-ui` 构建合并。
- `memory-web` 验证 Memory 根，磁盘场景验证 NVMe 根，保留两种启动条件。
- 夜间 GICv2/GICv3 使用不同中断控制器；LoongArch 当前只有一个 normal 组。

新增或修改检查先找已有契约和 suite，复用兼容启动；所需 features 取兼容并集。新增成员须说明必要性、独有失败信号、最小覆盖、资源 owner 及失败清理；应用自身的验证留在应用，默认只增成员、不增 CI 行。仅在启动条件不兼容或被测全局语义无法恢复时拆分启动。合批须保留原判定和负载，验证前部、中部、末部失败都不能返回通过。

## 探针profile与混合执行

功能编号、目录等初始化差异由声明传给探针，不复制检查逻辑：

```toml
[host_http_probe]
probe_script = "../probes/pool.py"
asset_dir = ".."
request_timeout_secs = 60

[host_http_probe.env]
AXVISOR_POOL_VM_IDS = "12,13,14"
AXVISOR_POOL_DIRECTORY = "/pool"
AXVISOR_POOL_BUILTIN_IDS = "1,2,3,4,6"
```

框架提供的HTTP地址、夹具目录、连接/请求预算优先于自定义env，不修改调用进程环境。混合组支持串口→API→串口→HTTP；全局fail_regex监控贯穿HTTP阶段和退出排空，任一失败中止后续检查。准备节点和功能成员分别计时；部分选择的整组上限取去重后的准备及功能预算之和与原组上限的较小值。

`requires` 按检查文件去重，不表示每次引用都重跑。每个 case window 由尚未执行的有效 prerequisite 和拥有该窗口的 case 组成。prerequisite 只做 prepare，不是独立功能测试，不声明 `case_cleanup_steps` 或 `cleanup_timeout`；它代 case 取得的资源，由 owner 在本窗口内收尾。suite 拥有并建立固件、磁盘和预置客户机等共享 fixture；case 负责回滚自己创建的客户机和改变的控制台、设备状态。新增客户机不能占用其他成员或终端耗尽夹具的编号，调整编号时同步更新 guest 配置、probe env 和期望集合。

owner 在自己的 TOML 顶层声明 `cleanup_timeout`（正整数秒，默认 5）和 `[[case_cleanup_steps]]`。按资源取得顺序登记，runner 在窗口完成、失败或超时后逆序收尾，包括 prerequisite 中途失败；该窗口的全部清理步骤共用独立截止时间。原检查错误和清理错误分别报告；任一失败都停止当前启动的后续窗口，即使原检查通过也不能忽略清理错误。不声明收尾的用例仍须保证没有资源泄漏。

收尾从新的串口步骤上下文开始；主机和客户机共用前台串口时，可显式写 `shell_prefix = ""`，不等提示符便发送切换快捷键。随后用普通提示符和输出判据确认恢复到正确控制台。只有确认资源不存在才视作已释放，其他错误不能静默忽略。`after_shell_cmd` 必须精确匹配同一 case window 内唯一的 `shell_cmd`，可以是 prerequisite 或 owner 的命令。runner 等到提示符并尝试发送后才启用对应清理，即使发送或其后断言失败也仍尝试收尾；未尝试的命令不触发对应清理。

原interleave/atomic-output及其专属重建准备已迁入[apps/suite控制台场景](../../../apps/suite/axvisor/qemu/aarch64/console/README.md)，两项仍共享一次手动触发的应用启动。general 现有四项均为 CI，整组选择不会带入手动检查。
