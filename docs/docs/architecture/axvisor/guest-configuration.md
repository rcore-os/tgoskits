---
sidebar_position: 3
sidebar_label: "客户机配置"
---

# Axvisor 客户机配置架构

客户机 TOML 是 VM 需求的持久化格式。`axvmconfig` 定义 schema，负责反序列化和配置内校验；`kernels/axvisor` 把它转换成 `AxVMConfigParams`，再由 AxVM 的 boot prepare 和设备 prepare 阶段补齐运行时事实。配置只表达客户机身份、启动输入、内存和设备选择，不允许用户填写设备地址、IRQ、MSI 或 LPI 等框架资源。

平台固定资源和分配算法见 [Machine 与资源规划架构](./machine-profile.md)，设备图之后的注册与中断路径见 [设备运行时与中断架构](./device-runtime.md)。model 的实现、注册和资源声明见 [Axvisor 模拟设备框架](./emulated-devices.md)。

## 1. 代码组成与运行阶段

客户机 TOML 从读取到变成设备图要经过四个阶段：`axvmconfig` 负责解析和校验，Axvisor 应用层完成参数转换，boot prepare 补齐启动资源，device prepare 把虚拟设备请求实例化为图节点。下表列出各阶段的代码位置与职责；修改配置行为时应先确定改动属于哪个阶段，再定位对应的模块。

构建配置的 `vm_configs` 生成 `/guest/builtin/configs` 的 builtin catalog。宿主启动时只索引配置，不分配 VM；`axvisor.vm_start=<id>[,<id>...]` 是宿主 cmdline 中的创建与启动选择器。没有 selector 时注册表为空，其余 builtin 或 `/guest` 动态池配置由 Web/shell 按 ID 延迟创建。

| 位置 | 主要类型或入口 | 职责 | 运行阶段 |
| --- | --- | --- | --- |
| `components/virtualization/axvmconfig/src/lib.rs` | `GuestConfig`、`VMBaseConfig`、`VMKernelConfig`、`GuestDevices`、`VirtualDeviceRequest` | 定义持久化 schema，完成 Serde 解析、boot/device 校验和兼容字段读取 | 配置读取 |
| `components/virtualization/axvmconfig/src/error.rs` | `AxVmConfigError` | 区分 TOML 形状错误、启动组合错误和设备选择错误 | 配置读取与校验 |
| `kernels/axvisor/src/config.rs` | `build_axvm_config` | 把配置字段转换为 AxVM 参数，注入应用拥有的串口后端，并在默认 catalog 上注册 `virtio-blk`、`virtio-net` | 应用层转换 |
| `components/virtualization/axvm/src/config.rs` | `AxVMConfigParams`、`AxVMConfig` | 承接 CPU、镜像、地址空间策略、内存、物理设备 selector、虚拟设备请求和 catalog | VM 创建前 |
| `components/virtualization/axvm/src/boot/prepared.rs` | `prepare_guest_boot`、`PreparedGuestBoot` | 按架构处理 DTB、固件和启动资源，返回准备后的 `GuestConfig` 与客户机 DTB | boot prepare |
| `kernels/axvisor/src/config.rs` | `sync_axvm_config_from_crate_config`、`set_boot_policy` | 把准备阶段新增的内存区域同步到 draft `AxVMConfig`，并设置 boot policy | 应用层同步 |
| `components/virtualization/axvm/src/configured.rs` | `ConfiguredDeviceCatalog`、`instantiate_node` | 按 model 查找构造器，把 `VirtualDeviceRequest` 的 model/options 转成 `DeviceNodeSpec` | device prepare |
| `components/virtualization/axvm/src/configured/append.rs` | `append_configured_devices` | 合并默认串口请求和用户请求，逐项调用 catalog，加入待规划设备图 | device prepare |
| `tools/axbuild/src/axvisor/mod.rs` | `jkconfig::run::<GuestConfig>` | 通过 `schemars::JsonSchema` 生成 menuconfig 所需 schema 并编辑 TOML | 构建工具运行期 |

`axvmconfig` 不依赖具体 Machine，也不分配硬件资源。`ConfiguredDeviceCatalog` 是请求进入设备图的转换点；catalog 的内置 model 和应用扩展项不是持久化 schema 的枚举。

## 2. 从 TOML 到设备图

`GuestConfig::from_toml()` 的顺序固定在 `axvmconfig/src/lib.rs`：先调用 `toml::from_str`，再执行 `validate_boot_config()`、`validate_memory_region_sources()` 和 `GuestDevices::validate()`。运行时设备树只公布实际取得的 RAM。

```mermaid
flowchart LR
    TOML["guest TOML<br/>base / kernel / devices"]
    SERDE["Serde 反序列化<br/>GuestConfig"]
    VALIDATE["boot/device validation<br/>启动矩阵、selector、ID、资源键"]
    CONVERT["kernels/axvisor::build_axvm_config<br/>应用层转换与 catalog 扩展"]
    DRAFT["draft AxVMConfig"]
    BOOT["prepare_guest_boot<br/>固件、DTB、镜像准备"]
    PREPARED_BOOT["PreparedGuestBoot<br/>prepared GuestConfig + guest DTB"]
    SYNC["kernels/axvisor sync<br/>同步新增内存、设置 boot policy"]
    AXCFG["prepared AxVMConfig"]
    REQUESTS["configured requests<br/>id + model + options"]
    CATALOG["ConfiguredDeviceCatalog::instantiate_node"]
    GRAPH["DeviceNodeSpec / declared graph"]

    TOML --> SERDE --> VALIDATE --> CONVERT --> DRAFT --> BOOT --> PREPARED_BOOT --> SYNC --> AXCFG
    AXCFG --> REQUESTS --> CATALOG --> GRAPH

    SERDE -. "parse：AxVmConfigError::TomlParse" .-> EP["解析错误"]
    VALIDATE -. "validation：AxVmConfigError" .-> EV["配置语义错误"]
    CONVERT -. "conversion：当前无独立 Result" .-> EC["字段转换边界"]
    BOOT -. "prepare/load：AxVmError + anyhow context" .-> EB["启动准备错误"]
    CATALOG -. "prepare：ConfiguredDeviceError<br/>映射为 AxVmError::InvalidConfig" .-> ED["设备装配错误"]
```

应用层转换本身主要是类型与所有权边界转换：

- `guest_type` 转为只选择默认设备与机器基线的 `GuestProfile`；`passthrough`、`disabled` 转为尚未解析的平台 selector。
- `entry_point`、镜像加载地址、CPU 参数和 `memory_regions` 写入 `AxVMConfigParams`。
- `devices.virtual` 原样保留为请求，catalog 由 AxVM 内置注册项与 Axvisor 的 `virtio-blk`、`virtio-net` 注册项组成。
- 若 `guest_type = "passthrough"`、用户没有填写 `devices.passthrough`，且 Machine 提供 `default_passthrough_device_path`，`build_axvm_config()` 会注入一个内部 selector。当前 AArch64、RISC-V 和 LoongArch Machine 使用 `/` 作为发现根；x86_64 不注入。
- `prepare_guest_boot()` 根据 host 固件和架构启动方式准备 DTB 并校验保留范围，返回持有准备后 `GuestConfig` 与客户机 DTB 的 `PreparedGuestBoot`。随后应用层在 `kernels/axvisor/src/config.rs` 调用 `sync_axvm_config_from_crate_config()`，把校验后的 `memory_regions` 写回 draft `AxVMConfig`，再设置 boot policy。设备 prepare 在这之后才把请求实例化为图节点。

Machine 负责选择固定串口、中断控制器与地址池，规划器负责解析图节点的资源。配置层只保留用户请求。相关算法见 [Machine 与资源规划架构](./machine-profile.md)。

## 3. 持久化 schema

顶层只有 `base`、`kernel`、`devices` 三个表。三者都使用 `#[serde(default, deny_unknown_fields)]`；`PhysicalDeviceRef` 也拒绝未知字段。这里的 `deny_unknown_fields` 只适用于固定形状结构。`VirtualDeviceRequest.options` 是开放的 TOML 表，由具体 model 在装配时解释。

### 3.1 `base`

`VMBaseConfig` 描述 VM 身份及 CPU 拓扑，每个字段都有缺省值。`guest_type` 决定默认设备与机器基线，其语义在 3.4 节展开；CPU 字段的转换目标集中在 `PhysCpuList`。

| 字段 | TOML 类型 | 缺省值 | 含义与约束 |
| --- | --- | --- | --- |
| `id` | 非负整数 | `0` | VM ID；注册阶段还会拒绝与现有 VM 重复的 ID |
| `name` | 字符串 | 空字符串 | VM 名称 |
| `guest_type` | `"virtualized"` 或 `"passthrough"` | `"virtualized"` | 决定默认设备与机器基线，见 3.4 节 |
| `cpu_num` | 非负整数 | `0` | vCPU 数量 |
| `phys_cpu_ids` | 整数数组或省略 | `None` | 配置 `phys_cpu_sets` 时表示各 vCPU 对客户机暴露的 ID；未配置时同时作为宿主 FDT CPU selector 与客户机 ID |
| `phys_cpu_sets` | 整数数组或省略 | `None` | 按数组位置给出各 vCPU 的最终宿主 pCPU affinity 位图；在 FDT-backed AArch64/RISC-V 路径中必须与 `phys_cpu_ids` 等长且每项只选择一个宿主 pCPU |
| `exclusive_vcpus` | 非负整数数组 | 空数组 | 选择从零开始编号的 vCPU，为每个 vCPU 申请一个宿主 CPU 租约 |

`phys_cpu_ids` 和 `phys_cpu_sets` 是 CPU selector，不是设备资源。当显式提供 `phys_cpu_sets` 时，FDT-backed AArch64/RISC-V 的 boot prepare 要求同时提供等长的 `phys_cpu_ids`；每个 mask 必须非零、落在宿主 CPU 位宽内并且只包含一个 bit，否则返回 `InvalidInput`。此模式下 `phys_cpu_ids` 只表达客户机可见的 vCPU ID，不要求该 ID 出现在宿主 FDT；缺失的 CPU 节点由 `FdtTree::ensure_guest_cpu_nodes()` 克隆并写入客户机 `reg`。未提供 `phys_cpu_sets` 时，`phys_cpu_ids` 仍按宿主 FDT CPU 节点解析并转换为单核 affinity。`PhysCpuList` 对 `cpu_num` 与数组长度的通用日志和缺省行为保持不变，配置方仍应主动保证 vCPU 数量与数组一致。

`VcpuPlacement::plan()` 校验每个独占 vCPU 都绑定到 `runtime.exclusive_cpu_pool` 中单独的逻辑 CPU。省略 CPU 亲和性时，共享 vCPU 使用可用的共享 CPU 集。AxVM 启动时一次申请所有租约，停机并完成线程和中断清理后释放。AArch64 独占 vCPU 在 GICv3 具备映射条件时使用硬件辅助的定时器投递。GICv2 使用软件投递。

默认 `console0` 模拟宿主调试串口的型号、地址、中断和固件身份：AArch64/RISC-V 从宿主 FDT 中选定的控制台读取，x86/LoongArch 从 ACPI SPCR 读取。没有选定串口时使用 machine profile 的固定资源；已经选定但描述无效时直接报错。镜像需要固定串口地址时，可在 `[[devices.virtual]]` 的串口 model 下指定 `address`。例如 Orange Pi 5 Plus 上使用 QEMU PL011 地址的 Linux 客户机配置 `model = "pl011-mmio"` 和 `address = 0x09000000`；此时串口地址优先于宿主，中断自动分配，固件描述使用最终资源。

#### CPU 调频

物理 CPU 调频控制权与客户机是否暴露调频接口分离。默认由宿主持有全部物理 CPU DVFS 控制资源；只有可信宿主启动参数显式委托时，才允许唯一一个 immutable builtin VM 作为 native owner。配置中不提供 per-VM owner 或自动推断字段，编译哪些驱动、驱动是否 probe 成功、是否存在 OPP、是否使用 `phys_cpu_sets` 或设备选择器都不改变归属。

宿主启动参数只接受一个显式入口：

```text
axvisor.native_cpu_dvfs_owner=<builtin VM id>
```

省略表示宿主保留控制权。参数重复、值为零/非数字、超出范围、指向不存在的 builtin 配置，或需要交接但平台无法证明安全时，都会明确失败，不会自动切换为其他模式；`axvisor.vm_start` 的语义不变。

- **宿主模式**：宿主 CPUFreq 驱动、thermal/DSU 限制、单策略 worker 和 `cpufreq.default_governor=<ondemand|performance>` 继续正常工作；可用 `cpufreq.fixed_frequency_hz=<hz>` 固定 OPP（受 thermal/DSU 约束并记录实际确认频率）。普通客户机不获得原生 CPU power control；需要调频接口的客户机使用 `virtual-cpufreq`（宿主归一化性能 hint），不能直接写物理 clock/PMIC/SCMI CPU 通道。
- **Native 模式**：仅启动参数授权的 builtin VM 可申请整组控制资源。要求 passthrough 地址空间、宿主派生固件（显式 `dtb_path` 无法核对物理 provider 对应关系而拒绝）、`phys_cpu_ids` 与实际 vCPU/pCPU 一一对应、客户机 CPU `reg` 与物理 CPU 身份一致、覆盖所暴露物理频域的全部 CPU，并通过现有 `exclusive_vcpus` / `VcpuPlacement` 取得独占 CPU 租约；不把 `phys_cpu_sets` 当成授权依据，也不另建 CPU allocator。显式设备选择器可用，但必须明确覆盖全部资源依赖，缺失时报告缺少的 provider，不会偷偷扩大直通范围。
- **互斥与错误**：native 授权与 `virtual-cpufreq` 互斥；资源委托后，其他 VM 的 `virtual-cpufreq`、Host governor/fixed 写接口和 guest hint 写入口返回 typed ownership conflict/unavailable。native 请求不满足条件时返回 `InvalidConfig`/`ResourceConflict`/`Unsupported`，不会静默剥离后继续。
- **资源清单**：平台适配层从可信宿主固件和 typed driver capability 发布不可变 `NativePowerResources`，包括频域/CPU/OPP、exact phandle+specifier provider、SMC function ID 与 shmem、mutable MMIO、clock/rail/DSU/PMIC/PVTM/NVMEM/thermal 依赖。AxVM 通用层不包含 RK3588 compatible、寄存器地址或固定 clock ID。未知 provider、无法安全划分的 SCMI agent/channel、缺少独立通道或 Host 必须资源无法释放时 fail-closed 为 `Unsupported`。
- **SCMI 与共享 provider**：宿主模式保留单个宿主 SCMI agent/锁，客户机只看到每 VM 私有 shmem 窗口；客户机看到虚拟 PSCI 1.0 与 SMCCC 1.2 只读探测，标准 Linux SCMI SMC conduit 可正常工作而生命周期仍由虚拟 PSCI 处理。doorbell SMC 经 runtime 的 `FirmwareCallPort` 做有界 length/header/type/reserved/protocol/resource 校验并回显 guest token，仅代理 BASE discovery 与当前 VM 已分配外设的 Clock 查询/同步安全配置（flags=0、标准 enable bit），BASE/Clock 发现结果按实际协议面和允许 clock 集合裁剪；平台级全局保护覆盖 CPU/DSU、DMC 内存控制器和宿主 console 等不可分配 clock，直通给该 VM 的设备（如根盘 MMC）clock 按分配白名单放行，不在白名单内的 host-owned/disabled/protected-provider clock 及未知/vendor/异步请求拒绝。真实 SCMI shmem、CPU 专用 GRF、PMIC bus、TSADC、OTP 等 mutable provider 的完整 MMIO 范围建模为固定 claim 的 `HostReplacement` 并拒绝 raw guest 访问，从 passthrough stage-2 打洞；指向这些受保护 provider 的客户机 `*-supply` 引用会被移除，若 MMC 控制器的 `vqmmc-supply` 指向 manifest 声明的受保护两级电压域（如 RK806 `vccio_sd_s0` 的 1.8 V/3.3 V），则改写为标准 `regulator-gpio` 客户机代理节点并配套一页固定 GPA 的虚拟 `wd,mbl-gpio` 控制寄存器；客户机切换状态的 MMIO 写入经 AxVM 按域/电压白名单校验后调用宿主 `VoltageDomainProxy` 执行受控调压和读回确认，VM 停止/复位/失败时恢复安全默认电压，客户机原有 UHS 能力属性保持完整；没有受控电压域能力时拒绝构建而不是静默降级；在启用 `native-power-protection` 的构建中，清单缺失或结构无效、未知 mutable provider 拒绝 VM 构建；未启用该能力的既有平台构建保留基线兼容白名单语义：PSCI/SMCCC 只读探测保持虚拟，仅宿主分配给该 VM 的 SCMI doorbell 以零参数转发 EL3，其余 SMC 返回 `SMCCC_RET_NOT_SUPPORTED`。只有独占 native owner 的精确 SMC doorbell 与授权通道可按当前 generation lease 转发，其他 VM 无真实 shmem 映射。
- **生命周期**：宿主级唯一 owner 与 generation lease 跨所有 `VmManager` 生效；provisional reservation 贯穿准备、创建、设备装配和 spawn，只有在设备/运行资源安装成功后才提升为当前 generation 的运行期 lease，创建/装配/spawn 失败随失败实例清理完成后再释放。lease 在 Ready/Running/Paused/Stopped 保持，销毁先停止 vCPU、排空固件/设备调用、撤销 generation、unmap shmem/MMIO 后由 `ControlExit`/RAII 释放。销毁后静态策略仍为 `DelegatedTo`，只能由原授权 builtin 以新 generation 重建，旧 generation 调用被拒；不会自动恢复 Host，运行时切回 Host 需重启且不带委托参数。直接映射物理设备且无法证明 DMA 停止的 passthrough VM 仍按现有保留契约拒绝管理 stop/reset/delete，需要宿主复位。
- **平台现状**：RK3588 的单一 SCMI agent 同时服务宿主外设，且整组 8 核与控制组全覆盖，无法满足当前独占 CPU 分区和独立通道要求。带显式委托 bootarg 启动时 AxVisor 在初始化阶段以 `Unsupported` typed 错误（`unsupported VM operation native CPU DVFS: ...`）明确失败（不会半禁用 Host CPUFreq 后继续或自动回退）；性能对照必须在**不设置**委托 bootarg 的 Host 模式下使用上述 Host 固定 OPP 方案，不报告 native 成功。

### 3.2 `kernel`

`VMKernelConfig` 覆盖入口地址、镜像来源、固件输入和内存描述，是三个表中字段最多的一段。其中多数地址字段在 boot prepare 阶段还会按架构和镜像格式调整，因此配置值是初始输入，不等于最终的加载布局。

| 字段 | TOML 类型 | 缺省值 | 含义与当前约束 |
| --- | --- | --- | --- |
| `entry_point` | 非负整数 | `0` | BSP 和 AP 的初始入口 GPA |
| `kernel_path` | 字符串 | 空字符串 | 内核镜像文件路径；打包输入为构建机路径，运行配置由 axbuild 重写为 `/guest/builtin/images/...` |
| `kernel_load_addr` | 非负整数 | `0` | 内核加载 GPA；部分架构启动流程会按镜像格式进一步调整 |
| `enable_bios` | 布尔值 | `false` | 旧启动开关；必须与 `boot_protocol` 一致 |
| `boot_protocol` | `"direct"`、`"multiboot"`、`"uefi"` 或省略 | 省略 | 省略时由 `enable_bios` 推导，见 3.3 节 |
| `bios_path` | 字符串或省略 | `None` | Multiboot 固件路径；UEFI 下也可作为兼容固件路径 |
| `uefi_firmware_path` | 字符串或省略 | `None` | UEFI 固件路径，优先于 `bios_path` |
| `bios_load_addr` | 非负整数或省略 | `None` | BIOS/UEFI 固件加载 GPA |
| `dtb_path` | 字符串或省略 | `None` | 客户机 DTB 镜像路径；架构 prepare 也可能生成或改写 DTB |
| `dtb_load_addr` | 非负整数或省略 | `None` | DTB 加载 GPA；prepare 可能依据内存布局重新计算 |
| `ramdisk_path` | 字符串或省略 | `None` | initramfs/ramdisk 镜像路径 |
| `ramdisk_load_addr` | 非负整数或省略 | `None` | ramdisk 加载 GPA |
| `cmdline` | 字符串或省略 | `None` | 客户机内核命令行；x86 Linux direct boot 要求提供，不承载宿主 `axvisor.vm_start` 选择器 |
| `memory_regions` | 具名记录列表 | 空列表 | 表达 RAM 来源、GPA 放置、大小及分配约束 |

配置不直接授予宿主地址。来源默认 `allocated`，位置默认 `fixed`；常见区域只需指定 `gpa` 和 `size`，普通 RAM 默认可读、可写、可执行。

生成客户机设备树时，AxVisor 保留 `[kernel].cmdline` 中显式指定的根分区挂载模式（`ro` 或 `rw`），不因继承 bootargs 的规则改写。省略 `cmdline` 并沿用设备树中已有的 `/chosen/bootargs` 时，只把 `--` 之前的独立 `ro` token 改成 `rw`：首尾 token 都正确处理，`root=/dev/ro`、`rodata=off`、参数值中的子串以及 `--` 之后的客户机参数内容保持不变。

```toml
[kernel]
memory_regions = [
    { gpa = 0x40000000, size = 0x10000000 },
    { placement = "identity", size = 0x10000000, physical_range = [0, 0x100000000] },
]
```

`identity` 使用实际获得的 HPA 作为 GPA，`physical_range` 为半开区间。`source = "assigned"` 必须通过 `region` 指向平台实际授予的命名 RAM owner，不能以 `gpa` 猜宿主位置；在没有真实 provider 签发 lease 之前，这类配置在解析阶段就被显式拒绝，不会退回成普通 reserved 映射。

`identity` 只在能把它落实为最终客户机地址的目标上生效：x86_64 与 LoongArch 的固件 RAM 清单、CMOS 低内存、固件 flash 尺寸和 ACPI 直通占用都要求已配置的 GPA，因此这两类目标在准备阶段（生成设备计划和固件之前）拒绝具名 `identity`，不会出现“接受配置但固件与映射各自描述不同内存”的状态。

旧的数字记录不再接受。固定 GPA 只指定客户机地址。需要相同物理地址时，把 `physical_range` 限定到同一段，分配器必须实际取得全部页面。若地址已占用或包含宿主保留区，启动失败。

### 3.3 启动协议矩阵

`BOOT_PROTOCOL_MATRIX` 定义在 `axvmconfig/src/lib.rs`。`validate_boot_config()` 先检查 `enable_bios` 与协议是否冲突，再按编译目标检查架构和固件输入。

| 有效协议 | `enable_bios` | 支持架构 | 固件要求 |
| --- | --- | --- | --- |
| `direct` | `false` | `x86_64`、`aarch64`、`riscv64`、`loongarch64` | 配置校验不要求固件路径或地址 |
| `multiboot` | `true` | 仅 `x86_64` | `bios_path` 可省略；一旦提供，必须同时提供 `bios_load_addr` |
| `uefi` | `true` | `x86_64`、`loongarch64` | 必须提供 `uefi_firmware_path` 或兼容的 `bios_path`，并提供 `bios_load_addr` |

省略 `boot_protocol` 时，`enable_bios = false` 推导为 `direct`，`enable_bios = true` 推导为 `multiboot`。例如 `enable_bios = false` 配合 `boot_protocol = "uefi"` 会返回 `BootProtocolConflict`，不会等到固件加载时才失败。

### 3.4 客户机 profile

`guest_type = "virtualized"` 使用默认虚拟设备及显式申请的直通资源；`guest_type = "passthrough"` 保留默认宿主设备继承及排除、替换体验。两者均从空 Stage-2 开始，只有真实授权才可映射。配置选择与硬件授权的顺序见 [Machine 与资源规划架构](./machine-profile.md#4-地址空间规划)。

### 3.5 `devices`

`GuestDevices` 用三个数组表达方向不同的设备选择：`passthrough` 把宿主设备加入客户机，`disabled` 从 passthrough 基线中排除设备，`virtual` 声明交给代码 catalog 的虚拟设备请求。三个数组都缺省为空；`virtualized` 客户机可以省略整个 `devices` 段。

| 字段 | TOML 类型 | 缺省值 | 含义与约束 |
| --- | --- | --- | --- |
| `passthrough` | `PhysicalDeviceRef` 数组 | 空数组 | 显式加入客户机的宿主物理设备 |
| `disabled` | `PhysicalDeviceRef` 数组 | 空数组 | 从 passthrough 基线移除的宿主物理设备 |
| `virtual` | `VirtualDeviceRequest` 数组 | 空数组 | 交给代码注册 catalog 的虚拟设备请求 |

当前 `PhysicalDeviceRef` 只有一个字段：`path`，值必须以 `/` 开头。具体设备使用完整的设备树节点路径；字面 `/` 只在 `guest_type = "passthrough"` 的 `passthrough` 列表中合法，表示根基线。`GuestDevices::validate(guest_type)` 拒绝非直通客户机在 `passthrough` 写 `/`，也拒绝任何客户机在 `disabled` 写 `/`。两张列表不能出现相同 path；PCI BDF、原始 MMIO 地址、端口和 IRQ 都不是当前用户 selector。

在从宿主 FDT 生成客户机设备树的路径上，`setup_guest_fdt_from_vmm()` 按下表解释 `passthrough`。根基线包含可分配的非 PCI 设备，未显式选择的 PCI 主桥会被剪除；宿主占用资源和 `disabled` 仍优先排除。

| 客户机类型 | `passthrough` 写法 | 设备选择语义 |
| --- | --- | --- |
| `passthrough` | `[]` 或 `[{ path = "/" }]` | 根基线；在 Machine 默认发现根为 `/` 时，两种写法等价 |
| `passthrough` | `[{ path = "/" }, { path = "/pcie@fe180000" }]` | 根基线加具体路径；被显式选择的主桥及其端点保留，其他主桥仍被剪除 |
| 任一类型 | 非空列表，只有具体路径、不含 `/` | 精确选择及其固件依赖闭包，不隐式增加根基线 |
| `virtualized` | `[]` | 不选择物理设备；仍可另行声明虚拟设备 |

Machine 的默认 selector 仅在 `guest_type = "passthrough"` 且用户 `passthrough` 为空时由应用层注入；非空列表使用用户提供的路径。解析器还要求客户机类型为 `Passthrough` 且运行时 selector 含 `/` 才启用根基线，避免直接构造 `GuestConfig` 的调用方绕过 TOML 校验后扩大设备范围。空列表在直通客户机上仍启用基线；要从无物理设备起步，应使用 `guest_type = "virtualized"` 和空 `passthrough`。

根基线模式下，若只选择 PCI 主桥下的端点，却没有显式选择覆盖该主桥的路径，解析器会在修改排除列表之前返回 `AxVmError::InvalidConfig`，并指出端点与所需主桥。应显式选择主桥，再按需列端点；自动放行父桥会连带暴露同桥其他端点。纯具体路径的精确模式保持既有语义，不增加这项基线检查。

实体板卡使用 `web` 时，`disabled` 还必须覆盖 Axvisor 实体网卡的完整宿主资源闭包。PCIe Host Bridge 被隐式过滤不代表独立 PHY、USB/DP Combo PHY、共享复位和时钟不会进入客户机；Orange Pi 5 Plus 的精确节点、失联现象和验证配置见[客户机控制台的实体板卡网络资源](./guest-console.md#8-实体板卡网络资源)。

一项 `[[devices.virtual]]` 包含固定字段和开放 options：

| 字段 | 类型 | 校验位置 |
| --- | --- | --- |
| `id` | 字符串；允许 ASCII 字母、数字、`-`、`_`、`.`、`@` | `GuestDevices::validate()`；同一 VM 内不得重复 |
| `model` | 小写 ASCII 字母、数字、`-`、`.` | `GuestDevices::validate()`；是否已注册到装配时才确定 |
| 其余键 | `toml::Table` 中的 model 私有 options | model 构造器调用 `deserialize_options::<T>()` 时检查类型和未知键 |

options 是开放表，因此不能对 `VirtualDeviceRequest` 整体使用 `deny_unknown_fields`。框架仍在解析期禁止以下精确键名进入 options：

```text
irq_id
base_gpa
base_hpa
legacy_base_gpa
legacy_length
mmio_base
pio_base
msi_device_id
msi_event_id
lpi_id
```

这里没有 `msi_*` 通配规则；只有列表中的 `msi_device_id` 和 `msi_event_id` 会作为框架资源键被拒绝。资源如何从 Machine、host 固件和规划器产生，见 [Machine 与资源规划架构](./machine-profile.md)。

### 3.6 共享内存设备示例

四端 QEMU 用例在每台客户机的清单中各声明一个 `ivshmem-pci` 端点。四端使用同一 `group_id`、`max_peers` 和 `output_size`，分别取 `peer_id` 0 至 3。以下是 ArceOS 客户机的设备条目，PCI 地址和 MSI-X 由设备图规划。[完整清单](https://github.com/rcore-os/tgoskits/blob/dev/tests/system/axvisor/qemu/aarch64/ivshmem-mix/configs/peer-0.toml)

```toml
[[devices.virtual]]
id = "ivshmem0"
model = "ivshmem-pci"
group_id = 9
peer_id = 0
max_peers = 4
output_size = 0x18000
```

已注册 model 及其 options 见 [Axvisor 模拟设备框架](./emulated-devices.md)。未注册 model 仍能通过 TOML 解析和配置校验，但会在 `ConfiguredDeviceCatalog::instantiate_node()` 返回 `UnknownVirtualDeviceModel`。

## 4. 序列化、schema 与工具

固定形状的 `GuestConfig`、`VMBaseConfig`、`VMKernelConfig`、`GuestDevices` 和 `PhysicalDeviceRef` 拒绝未知字段。拼错顶层字段、已经移除的 `emu_devices`，或在物理 selector 中写入 `irq`，都会成为 `AxVmConfigError::TomlParse`。开放的 model options 则推迟到对应构造器解释。

桌面 `std` 构建下，这些配置类型派生 `schemars::JsonSchema`。`VirtualDeviceRequestSchema` 只为通用工具声明 `id` 和 `model`；model 私有 options 不可能由通用 schema 穷举。`cargo xtask axvisor config vm` 对应的实现通过 `jkconfig::run::<axvmconfig::GuestConfig>()` 启动 menuconfig，读取的就是这份 JSON Schema。

序列化输出遵循当前 canonical 格式：

- 只输出 `guest_type = "virtualized"|"passthrough"`，不输出数字 `vm_type`。
- `devices` 只包含 `passthrough`、`disabled` 和序列化名 `virtual`。
- 旧字段没有迁移警告或静默回退；除 `vm_type` 只读 alias 外，写入旧字段会直接失败。

## 5. 失败阶段与故障定位

同一份配置可能在解析、配置校验、应用转换、boot prepare 或 device prepare 失败。先看 Axvisor 添加的 context，再按下表定位 owner。

| 现象 | 阶段 | 错误来源 | 排查重点 |
| --- | --- | --- | --- |
| TOML 括号、类型、表层次错误，或固定形状结构出现未知字段 | Serde parse | `AxVmConfigError::TomlParse`，内部为 `toml::de::Error` | 原始 TOML 行列、字段拼写、字段类型；不要在物理 selector 中加入额外键 |
| `enable_bios` 与协议冲突、架构不支持协议、UEFI 缺路径或加载地址 | boot validation | `BootProtocolConflict`、`UnsupportedBootProtocol`、`MissingFirmwarePath`、`MissingFirmwareLoadAddress` | 对照 `BOOT_PROTOCOL_MATRIX`，确认目标架构和固件字段 |
| path 不是绝对路径，或同一路径同时出现在 `passthrough` 与 `disabled` | device validation | `InvalidPhysicalDevicePath`、`ConflictingPhysicalDeviceSelection` | 使用 host DT 中的完整节点路径；从两张列表中移除冲突项 |
| 非直通客户机在 `passthrough` 写 `/` | device validation | `RootBaselineSelectorNotAllowed` | 核对 `guest_type`；虚拟化客户机只选择具体设备路径，空列表表示不选择物理设备 |
| 任一客户机在 `disabled` 写 `/` | device validation | `RootSelectorNotDisableable` | `disabled` 只列具体设备；若无需物理设备，使用 `virtualized` 加空 `passthrough` |
| 根基线模式只选择被剪 PCI 主桥下的端点 | boot prepare，生成客户机 FDT | `AxVmError::InvalidConfig` | 按错误中的路径显式选择主桥，或删除端点选择器；拒绝之前不会留下部分主桥排除状态 |
| 两个虚拟设备使用相同 `id` | device validation | `DuplicateVirtualDeviceId` | ID 是 VM 内稳定图节点标识，必须唯一 |
| options 出现框架资源键 | device validation | `ForbiddenVirtualDeviceResourceOption` | 只检查 3.5 节列出的精确键；删除地址/IRQ/MSI/LPI 输入，让规划器分配 |
| model 名格式合法但未注册 | device prepare 的请求转换 | `ConfiguredDeviceError::UnknownVirtualDeviceModel`，随后映射成 `AxVmError::InvalidConfig` | 核对 model 拼写，并确认 AxVM/Axvisor catalog 装配点确实注册了该 model |
| model 私有 option 类型错误或出现 model 不接受的键 | device prepare 的请求转换 | `ConfiguredDeviceError::InvalidOptions` | 对照该 model 的强类型 options；通用 JSON Schema 不校验这部分 |
| model 已找到，但缺少架构能力或构造条件 | device prepare | `ConfiguredDeviceError::Instantiation` 或后续图/资源错误 | 先看设备名和 model，再查 Machine 能力及资源计划；细节见运行时和模拟设备文档 |
| 镜像路径或内存布局无效 | boot prepare/load | `prepare_guest_boot`、`prepare_memory_layout` 或 `load_images` 返回的 `AxVmError` | 检查当前根中的文件路径、加载地址和至少一段有效内存 |

应用层 `build_axvm_config()` 当前返回 `AxVMConfig` 而不是 `Result`，所以它没有独立的可恢复错误枚举。builtin catalog 只在 `load_builtin_catalog()` 阶段索引和校验 TOML；之后的 boot prepare、`AxVM::new`、memory prepare、image load 和 `vm.prepare()` 都在 `ensure_vm(id)` 或宿主 selector 的创建事务中添加 `VM[id]` context。日志中若已经出现 `prepare devices and vCPUs`，问题就不在 TOML Serde 阶段。

CPU selector 与 `cpu_num` 的通用长度不一致仍不在表中作为统一失败项：`PhysCpuList` 可能只产生一条日志，缺项继续使用默认值，多余项被忽略；排错时应直接对照 `cpu_num` 检查数组。例外是 FDT-backed AArch64/RISC-V 的显式 affinity 路径：`phys_cpu_ids` 与 `phys_cpu_sets` 不等长、mask 越界、为零或包含多个 bit 时，boot prepare 会以 `InvalidInput` 失败，因为这些值会直接决定客户机 CPU 投影和宿主调度亲和性。

## 6. 测试覆盖

配置相关测试分布在四个位置，分别覆盖 schema 解析、请求到设备图的装配、串口覆盖的确定性规划和应用层同步。修改持久化字段、兼容规则或设备请求格式后，应据此确定需要重新运行的最小测试集。

| 测试位置 | 覆盖内容 |
| --- | --- |
| `components/virtualization/axvmconfig/src/test.rs` | 三段顶层 schema、内存映射反序列化、用户内存区域计数、开放 options、重复 ID、精确资源键拒绝、物理 selector、旧字段拒绝、canonical 序列化不输出 `vm_type`、JSON Schema 和启动错误类型 |
| `components/virtualization/test_crates/virtualization-tests/tests/configured_device_graph.rs` | 自定义注册项、`ConfiguredDeviceCatalog::instantiate_node()`、未知 model、非法/未知 options，以及请求到设备图和运行时资源的一致性 |
| `components/virtualization/axvm/src/configured/append.rs` 内单元测试 | `console0` 串口覆盖与额外串口的确定性资源规划 |
| `kernels/axvisor/src/config.rs` 内单元测试 | boot prepare 增补内存后同步回 `AxVMConfig` 的应用层边界 |

修改持久化字段、兼容规则或设备请求格式后，至少运行：

```bash
cargo test -p axvmconfig
cargo test -p virtualization-tests --test configured_device_graph
```

第一条验证解析、校验、序列化和 schema；第二条验证请求确实能经过 catalog 变成设备图。只更新 menuconfig schema，或只让 TOML 解析通过，都不能证明运行时装配仍然成立。
