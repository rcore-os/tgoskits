# Axvisor 宿主与客户机设备树身份

本文定义宿主资源与客户机固件节点的对应规则。实现位于 `components/virtualization/axvm/src/boot/fdt/core/`，资源归属仍由既有设备图和 VM 配置决定；phandle 转换不新增资源分配权限。本次修改需要在合入前接受虚拟化领域设计审查。

以下带日期、提交号和 `--test-case smoke` 的命令是当时的验证记录，保留原样。当前仓库已迁移选择器：AArch64 的对应双客户机 shell/block 检查为 `qemu/aarch64/general/shell-and-block`，RISC-V 为 `qemu/riscv64/smoke/shell-and-block`；复验应使用这两个完整路径，旧命令不再是当前执行入口。

## 1. 节点对应

DTSpec v0.3 的 [phandle 定义](https://devicetree-specification.readthedocs.io/en/stable/devicetree-basics.html#phandle)规定编号在单棵设备树内唯一。宿主和客户机可以重复使用相同数字，但不能据此认定两个节点是同一设备。

### 1.1 机器设备替换

`interrupt::phandle::controller_node()` 根据当前单一机器控制器角色选择 GIC 或 PLIC，多个候选直接报错。`phandle::install()` 保留所选客户机节点的编号，宿主 profile 的编号只作为缺少客户机编号时的分配提示。新设备的中断引用由 `fdt_interrupt_binding()` 从最终客户机树取得，运行时控制器 ID 仍由设备图校验。

客户机调压器引用的虚拟 GPIO 只在当前设备树中有效。`project_protected_power_providers()` 在创建节点前检查宿主和客户机是否已占用调压器或 GPIO 路径，遇到冲突就拒绝配置。它将新建 GPIO 的 phandle 记录在 `ProjectedPower.gpio_phandles` 中。`resolve_device_paths()` 在重新解码的客户机树中查找这些 phandle，从直通选择和依赖遍历中排除对应节点。这样即使选择根节点直通，也不会为虚拟 GPIO 申请物理映射或中断。

`resolve_projected_passthrough()` 按同一份路径集合计算中断路由与映射。两项校验都成功后才更新虚拟机配置。RISC-V 的 `GuestFdtPolicy` 要求物理 IRQ 和 MMIO 都有宿主 DTB 依据。`PassthroughFirmware::interrupts()` 按设备路径从宿主树解析中断，`decode_external_source()` 根据控制器类型校验说明符。PLIC 只接受一个源号，APLIC 还要求第二个单元指定触发方式。控制器类型与说明符不符时，虚拟机创建失败。

客户机的单单元说明符无法表达 APLIC 的触发方式。`validate_guest_plic_sources()` 要求客户机引用已启用的 PLIC，源号在 `1..=riscv,ndev` 内，且与宿主源号逐项一致。发布前通过 `guest_plic_controller()` 确认客户机只有一个启用的 PLIC，避免不同父节点上的同号来源被合并。`PassthroughFirmware::mappings()` 还会核对两棵树中对应设备的寄存器和 PCI 窗口，拒绝不一致的物理映射。

物理匹配复用 `device::owns_device_resources()` 的资源判定。只有携带非空 `reg`、`ranges`、`interrupts` 或 `interrupts-extended` 的节点才进入该匹配，`/aliases` 等客户机独有描述节点不要求存在宿主同路径。`/cpus` 及其子节点描述客户机执行拓扑，由机器模型处理，不参与物理 IRQ 路径匹配。即使直通选择根节点，超额分配时合成的 CPU 节点也无需对应宿主节点。

ITS 允许多实例。`its::install_registers()` 先按 profile 路径绑定；路径不同时，只接受唯一的相同寄存器区间，不按遍历顺序或相同 compatible 猜测。路径已被另一类设备占用、重复绑定或客户机 ITS 缺少对应实例均拒绝。`timer::install_machine_timer()` 通过唯一的 Arm architectural timer 角色保留客户机路径与 phandle，再更新宿主提供的定时器资源。串口继续使用已有 console identity 和 `replacement_phandle()`。

### 1.2 跨树导入

`FdtTree::copy_subtree_from()` 调用 `import::copy_subtree()`，在目标树副本中先创建全部节点，建立来源 `NodeId` 到客户机 `NodeId` 的对应表，再在来源树解析引用并写入目标编号。修改只作用于导入属性，不扫描替换客户机原有的同值整数；源树保持不变。任一步失败都不提交目标副本。

`reference_offsets()` 按属性绑定跳过 clock、IOMMU、GPIO 等参数，处理 `interrupts-extended`、`interrupt-map`、`msi-map` 和 `iommu-map` 的引用位置。MSI 映射格式依据 [Linux v6.12 PCI MSI binding](https://raw.githubusercontent.com/torvalds/linux/v6.12/Documentation/devicetree/bindings/pci/pci-msi.txt)。子树外依赖和未知属性绑定会拒绝导入；调用者必须扩展真实绑定语义，不能通过相同编号、相同 compatible 或自动导入硬件来绕过错误。已有客户机属性不受导入属性白名单限制。

## 2. CPU 与兼容边界

显式客户机 DTB 的 CPU 必须与实际 vCPU 执行身份一致，同时不能把宿主供电和频率控制能力隐式交给客户机。`cpu::project_cpus()` 将这一策略与通用引用转换分开。

### 2.1 CPU 投影

未配置显式 `phys_cpu_sets` 时，按 `phys_cpu_ids` 选择宿主 CPU，并只投影执行所需的标量属性；配置显式 affinity 时，`phys_cpu_ids` 只表示客户机 CPU 身份，宿主选择由最终 mask 决定。已有客户机 CPU 优先按相同硬件地址对应；宿主选中集合与客户机均为单 CPU 时允许唯一角色对应，并保留客户机 phandle。其他无法确定的对应关系直接报错。投影不复制宿主 OPP、供电、idle-state、cache provider 引用，也不保留整机 `cpu-map`，避免描述未分配的硬件与拓扑。

宿主 CPU 的硬件身份以 `reg` 为准，节点名称只用于定位。`tree::cpu_reg_address()` 为默认亲和解析、`need_cpu_node()` 过滤及 `ensure_guest_cpu_nodes()` 补齐提供同一解释，避免把固件的 `cpu@10` 标签误当成硬件编号 `0x10`，或者为已有的硬件线程重复生成 CPU 节点。若补齐的虚拟 CPU 与已保留的 CPU 节点路径同名，生成器会拒绝该配置并报告冲突路径。配置仍使用硬件线程标识，再由运行时拓扑转换为宿主逻辑 CPU；显式 `phys_cpu_sets` 的客户机身份与宿主亲和分离规则保持不变。

在启用 `native-power-protection` 能力的构建中，AxVisor 不再转发原始 SCMI mailbox 或未经授权的 SMC。PSCI 生命周期保持虚拟实现；Host 模式的 SCMI SMC doorbell 由 runtime 经 `FirmwareCallPort` 路由到每 VM 私有 shmem 的有界协议代理，native owner 仅按精确通道 function ID、当前 live generation 与严格 SMC 参数转发门铃。未经路由或未授权的 SMC 返回规范的 `NOT_SUPPORTED`/`DENIED` 及正确寄存器/PC。未编译该能力的既有平台构建保留由编译期 capability 门控的基线兼容白名单行为：仅虚拟 PSCI/SMCCC 只读探测并转发宿主分配给该 VM 的 SCMI doorbell（零参数），其余 SMC 返回 `SMCCC_RET_NOT_SUPPORTED`，避免扩大既有平台的 guest→EL3 访问面。

#### 客户机原生 CPU DVFS

默认宿主持有物理 CPU DVFS 资源；只有宿主可信 bootargs `axvisor.native_cpu_dvfs_owner=<builtin VM id>` 显式授权唯一 immutable builtin VM 时，才为该 VM 解析 native grant。删除所有依据驱动 feature/probe 状态、根选择器、任意 CPU OPP 或显式 `phys_cpu_sets` 的自动推断路径。

native grant 要求 passthrough 地址空间、宿主派生固件、`phys_cpu_ids` 与实际 vCPU/pCPU 一一对应、客户机 CPU `reg` 与物理 CPU 身份一致、覆盖所暴露物理频域全部 CPU，并取得现有 `exclusive_vcpus` / `VcpuPlacement` 独占 CPU 租约；显式 selector 必须覆盖全部 provider 依赖，缺失时报告缺少的依赖，不能隐式扩大直通。`project_cpu_power_dependencies()` 不再接收布尔值，而按已校验 grant 与实际物理域保留授权 CPU 的 OPP、clock、supply、PVTM、NVMEM、thermal 引用，校验全部 phandle/specifier 与传递依赖；非授权 CPU 节点一律剥离物理调频绑定，CPU idle-state 与 cache 引用始终移除。

**宿主派生 DTB 与用户提供 DTB 使用同一最终资源校验和访问控制契约。** 显式 `dtb_path` 无法在 native 模式核对物理 provider 对应关系，申请 native grant 时明确拒绝。非 native 显式 DTB 的 CPU 电源属性按与宿主派生固件相同的规则剥离，宿主专用 provider 的访问属性从描述节点移除，指向这些 provider 的客户机 `*-supply` 引用被移除，MMC 控制器的 `vqmmc-supply` 若指向 manifest 声明的受保护两级电压域，则投影为标准 `regulator-gpio` 代理节点和配套的虚拟 `wd,mbl-gpio` 控制页，保留客户机原有 UHS/1.8 V 能力属性；客户机对虚拟 GPIO 的每次档位写入都由 AxVM 按域和允许电压校验后调用宿主 `VoltageDomainProxy` 执行，VM 退出/复位恢复默认电压，没有受控电压域时 fail-closed 报错而不是删除能力属性；真实 SCMI shmem 和 mutable provider 区间由设备图固定 claim 与 stage-2 打洞保护；显式 passthrough/memory 与受保护区间重叠返回 `InvalidConfig`，不能通过自带设备树获得物理控制权。生成器输出的 DTB/ACPI 资源引用与 `ResolvedDeviceGraph`、stage-2 映射和设备访问路由一致。

宿主级唯一 owner/generation lease 跨所有 `VmManager` 生效；provisional reservation 贯穿准备、设备装配和创建，安装成功后提升为当前 generation lease，准备/创建/设备失败时随失败实例清理完成后再释放。停止/重置保留所有权；销毁时先停 vCPU、排空调用、撤销 generation、解除映射并释放，之后仅允许原授权 builtin 以新 generation 重建。直接映射物理设备且无法证明 DMA 停止的 passthrough VM 仍遵守现有 #3427 保留契约，管理 stop/reset/delete 被拒绝并需要宿主复位，native lease 不绕过该保护。complete 资源事实由平台不可变 `NativePowerResources` 清单描述，通用 AxVM 不含平台常量；缺少或无法验证清单、平台无法安全交接时 fail-closed 为 `Unsupported`，显式委托启动在 AxVisor 初始化时明确失败，不会半禁用后继续。详见[客户机配置中的 CPU 调频](../docs/docs/architecture/axvisor/guest-configuration.md#cpu-调频)。

### 2.2 失败与验证

`phandle_index()` 拒绝重复、保留值、错误长度以及 `phandle` 与 `linux,phandle` 不一致的输入。最终运行期固件输出再次检查编号唯一性。它不是任意厂商 binding 的全树语义校验器；未改写的客户机属性仍由对应设备模型和客户机驱动的契约约束。

回归测试在进程内使用真实 `fdt-edit` 解析、编码和 AxVM 合成逻辑，证明编号冲突时身份保留、timer 路径差异、跨树转换不修改参数及客户机已有引用，以及导入失败不改变目标树。CPU 投影使用现有板卡 DTB 检查真实宿主依赖不会进入独立客户机。原实现上的三个确定性失败由 `cargo xtask test --since` 取得；最终使用同一入口、`cargo xtask clippy --package axvm` 和受影响的 AArch64、RISC-V QEMU 启动用例验证。

修改只影响启动期的固件构造，不增加运行期查询或全局状态。导入使用一次目标树副本和节点对应表，空间与树大小成正比；未进行启动性能基准。没有配置格式或持久状态迁移，回滚代码即可恢复旧行为，但旧版会恢复编号冲突风险。实体板卡与独立客户机组合仍需要实际运行证据；QEMU 结果不能替代板卡验证。

2026-10-02 本地验证通过：`cargo xtask test --since 72a6a69f3` 选中 `axvm` 和 `virtualization-tests`，两个 AxVM 功能组合分别通过 453、470 项测试，关联集成测试通过 10 项；`cargo xtask clippy --package axvm` 的 25 个组合全部通过。`cargo xtask axvisor test qemu --arch aarch64 --test-case smoke` 与对应 `--arch riscv64` 命令均以退出码 0 完成，各通过 1/1 用例，覆盖双 Linux 客户机启动和磁盘隔离。实体板卡未运行。

## 3. 固件声明与资源授权

`GuestConfig.kernel.memory_regions` 和设备选择器只表达用户意图；映射授权由实际内存 owner、平台资源和设备 grant 签发。Guest DTB 是最终已授权布局的描述，不能通过 DTB 输入补齐 HPA 映射。

### 3.1 保留内存

`/reserved-memory` 是 Guest 布局描述，不自动授权任何宿主物理区间。根据最终 RAM lease 校验固定/identity GPA 覆盖；动态 `size` 由客户机在其 RAM 内分配，不新增宿主映射。配置如需真实保留 RAM，必须引用由平台签发的 `AssignedRamLease`；见 [Stage-2 资源授权](axvisor-stage2-ownership.md)。

保留区不等于物理授权，依据 [reserved-memory binding](https://raw.githubusercontent.com/devicetree-org/dt-schema/main/dtschema/schemas/reserved-memory/reserved-memory.yaml)。输出设备树前，逐段检查静态节点的 `reg` 是否完全落在已授权的客户机 RAM 并集内。任意一段越界就移除整个节点，避免客户机驱动访问未映射的固件地址。若启用的设备仍引用该节点，则拒绝启动。两种 profile 都由空 Stage-2 开始，确需访问额外区段时必须由实际资源 owner 授权。地址溢出、错误 `reg` 布局和不支持的地址转换继续报错。

### 3.2 依赖与禁用

引用布局统一由 `references::reference_offsets()` 解码；导入拒绝未知绑定，发现路径保留未知普通属性，但已知引用必须完整有效。依赖闭包可以补齐描述性节点；具有寄存器、总线映射或中断资源的 provider 必须被选择且取得实际资源授权。参数值即使等于其他节点的 phandle，也不会授予那个节点的 MMIO 或 IRQ。

`device::provider_nodes()` 按引用绑定保留 provider 的描述性子节点：`*-supply` 保留 [regulator binding](https://raw.githubusercontent.com/torvalds/linux/v6.12/Documentation/devicetree/bindings/regulator/regulator.yaml) 定义的 `regulator-state-standby`、`regulator-state-mem`、`regulator-state-disk`；`operating-points-v2` 保留 [OPP binding](https://raw.githubusercontent.com/torvalds/linux/v6.12/Documentation/devicetree/bindings/opp/opp-v2-base.yaml) 中的 OPP 条目，并继续解析其 `required-opps` 引用。其他后代不会因为父节点被引用而自动进入客户机树。描述性子节点也经过资源授权检查；显式排除可选状态子节点时，保留仍被引用的无资源父节点身份。

`interrupt::is_machine_interrupt_provider()` 按受支持的完整 `compatible` 识别 GIC、ITS、PLIC 及已实现的 LoongArch 机器控制器。派生筛选、禁用检查、宿主资源保护与直通 IRQ 提取共用这一判断，不根据 `interrupt-controller`、`intc` 等节点名前缀或 compatible 子串推断机器角色。普通外设中断控制器遵循设备选择与显式禁用配置；机器控制器继续由设备模型管理。

显式 `devices.disabled` 在派生与提供 DTB 两条路径都删除整棵子树，剩余启用消费者引用被删除 provider 时启动失败；别名随目标清理。机器控制器、定时器等替换节点不因物理直通排除而消失，但用户显式禁用必需机器节点属于配置冲突。检查与修改在临时树上完成，失败不发布 DTB。最终运行期拒绝设备安装重新引入配置禁用的节点。固件原有 `status = "disabled"` 的图端点可以保留引用身份，但不取得 MMIO/IRQ；这与用户显式禁止 provider 的配置语义不同。

启动扫描和索引只用于当前固件，临时内存随构造结束释放。早期 FDT 身份重构的测试记录不证明新 Stage-2 授权和属性交接，仍需对迁移后的 QEMU 及板卡配置验证。


### 3.3 CPU 引用投影与迁移边界

`prune_cpu_references()` 在宿主派生 DTB 中按同一绑定解析器裁剪 PLIC 上下文与 thermal cooling-map 中未分配 CPU 的条目；空 cooling-map 删除，整机 `cpu-map` 不再保留。显式客户机 DTB 在 `cpu::project_cpus()` 完成后也经过该步骤：执行属性投影删除 `#cooling-cells`，因此即使保留 CPU phandle，也移除指向该 CPU 的 cooling-device 条目。混合 cooling-map 中的风扇等非 CPU 条目及其参数保持原样，解码使用替换前客户机树的绑定布局，不从宿主 phandle 推断引用。普通设备 provider 丢失仍然报错。真实 OrangePi DTB 测试会继续经过资源提取使用的依赖解析入口，防止只检查编码成功而漏掉筛选后的悬空引用。

`disabled::apply()` 通过 `timer::is_architectural_timer_node()` 保护 `arm,armv8-timer` 和 `arm,armv7-timer`，不根据 `timer@...` 名称禁止用户排除普通板级定时器。`is_machine_timer_node()` 继续用于原有物理资源保护和机器定时器安装时的固件清理；允许显式禁用普通定时器不会新增物理直通能力。

仓库 OrangePi 宿主 DTB 中的固定 CMA 区间为 `[0x10000000, 0x20000000)`，ramoops 为 `[0x110000, 0x1f0000)`。这些描述不授予 `linux-smp1.toml`、`starry-smp1.toml` 对相应 HPA 的访问，也不证明旧配置中其他地址是可用的保留 RAM。若板卡用例依赖这些区域，迁移时须核对真实启动内存图、设备依赖及对应授权，不能用覆盖告警认定驱动可用。新的 virtualized virtio-blk 配置不采用宿主整树直通，ROCK 4D 提供的客户机 DTS 没有这些保留区。

### 3.4 验证结果

2026-10-02，`cargo xtask test --since cb984a697` 选中 `axvm` 和 `virtualization-tests`，两个 AxVM 功能组合分别通过 453、470 项测试，关联集成测试通过 10 项。三个授权回归用例先在旧实现上确定失败，真实 OrangePi 二次解析用例也先复现了 CPU cooling-map 悬空引用，再验证修复。既有保留区差集辅助函数及三个对应测试随隐式映射逻辑删除，覆盖由实际授权校验测试承担。

最终 `cargo xtask clippy --package axvm` 的 25 个组合全部通过。`cargo xtask axvisor test qemu --arch aarch64 --test-case smoke` 及对应 `--arch riscv64` 命令均以退出码 0 完成，各通过 1/1，验证双 Linux 客户机启动及磁盘隔离。`cargo fmt --package axvm` 与差异检查通过；实体板卡未运行，旧板卡保留区设备的实际可用性不在 QEMU 证据覆盖范围内。


兼容性调整后，覆盖不足由拒绝启动改为告警，保留原 DTB 且不追加映射；格式错误与地址溢出的拒绝继续保留。更新后的同一回归测试先在严格版本上失败，再在兼容版本上通过。`cargo xtask test --since 96082412b` 的两个 AxVM 功能组合及关联集成测试分别通过 453、470、10 项；`cargo xtask clippy --package axvm` 通过 25 项，AArch64 QEMU smoke 通过 1/1。OrangePi 实机未运行。


2026-10-02 筛选修复验证：先在 `bbb89d8ee` 的旧实现上复现普通中断控制器强制保留、显式禁用被拒绝和描述性子节点丢失，共三个确定性失败。将最终修改提交为临时工作树快照后，`cargo xtask test --since bbb89d8ee` 的两个 AxVM 功能组合分别通过 455、472 项，关联集成测试通过 10 项；当前工作区与已测源码快照一致，主分支未新增提交。`cargo xtask clippy --package axvm` 通过 25 项，`cargo fmt --package axvm` 和差异检查通过。

AArch64 QEMU smoke 通过 1/1。RISC-V smoke 首次在第二个客户机启动阶段超时（300 秒），修复前 `bbb89d8ee` 的同用例对照通过，随后当前修复的同用例复测通过 1/1，完成双客户机启动和磁盘隔离检查。首次超时原因尚未定位，不能据复测通过认定启动稳定性问题已排除；实体板卡未运行。

2026-10-02 CPU cooling 与定时器禁用修复：增强现有 CPU 投影及定时器安装测试，先在未修复实现上分别确认 cooling-map 残留和普通定时器禁用被拒绝，两种 AxVM 功能组合均出现这两个确定性失败。修复后以隔离工作树提交快照运行 `cargo xtask test --since bbb89d8ee`，两个组合分别通过 455、472 项，关联集成测试通过 10 项；主工作区源码与该快照一致。测试同时验证混合 cooling-map 的非 CPU 条目和参数得到保留、最终树可再次解析依赖，以及架构定时器仍禁止显式禁用。

本轮 `cargo fmt --package axvm`、差异检查及 `cargo xtask clippy --package axvm` 的 25 项检查通过。AArch64 和 RISC-V 的 `cargo xtask axvisor test qemu --arch <arch> --test-case smoke` 均通过 1/1，完成双客户机启动与磁盘隔离检查；实体板卡未运行。此前 RISC-V 超时的根因仍未定位，本轮通过不改变该限制。

## RISC-V 虚拟 AIA

AxVM 默认使用 PLIC。QEMU virt 和 BananaPi-K3 上可以在显式客户机 DTB 的根节点声明布尔属性 `axvisor,virtual-aia`。参考[客户机模板](../../tests/system/axvisor/qemu/riscv64/aia/riscv-aia-guest.dts)。每台虚拟机只配置一个固定到单个宿主核的 vCPU。QEMU 宿主启动参数需要开启 `aia=aplic-imsic,aia-guests=7`。不满足绑核条件、宿主目标核没有对应的 S 级 IMSIC 或请求了物理中断、地址直通时，创建失败。要使用虚拟 PLIC，可直接选用[PLIC 模板](../../platforms/axplat-dyn/boards/qemu-riscv64/axvisor/guests/riscv-plic-guest.dts)对应的 DTB。

启用虚拟 AIA 的客户机 CPU 必须声明 `ssaia`。存在 `riscv,isa-extensions` 时以该列表为准，缺少列表时检查旧式 `riscv,isa`。模板沿用现有 PLIC 的地址、phandle 和控制台源号。AxVM 在同一窗口安排 16 KiB APLIC 和紧随其后的 4 KiB IMSIC 门铃。最终树删除选择属性和 PLIC 专用属性，APLIC 保留原控制器 phandle，`msi-parent` 引用在客户机树中新分配的 IMSIC phandle。IMSIC 的 `interrupts-extended` 指向客户机 CPU 中断控制器的外部中断 9。串口采用高电平，配置设备按设备图中的触发方式生成两单元说明符。转换前先按 PLIC 的单单元格式解析直接声明或继承的 `interrupt-parent`，以及 `interrupts-extended` 中每条引用。混合引用只扩展指向该 PLIC 的条目，其他控制器的参数和顺序保持不变。当前不支持将 `interrupt-map` 中的 PLIC 路由转换为 APLIC 路由，遇到此类模板时拒绝创建。最终树再次检查禁用路径和 phandle。

首次绑定之前，设备回调持有运行绑定锁直接更新虚拟 APLIC 的线路。绑定后没有旧电平需要重放。运行结束后丢弃未绑定的回调。活动运行期内，设备在中断发布保护范围内同步更新虚拟 APLIC，再释放域锁并唤醒 vCPU。同一线路先撤销再拉高时，APLIC 能观察到两次变化。单 vCPU 对 APLIC 或 IMSIC 门铃的 MMIO 写入由当前 vCPU 在下次进入客户机时处理，无需额外唤醒自己。PLIC 继续使用原有队列。控制器把生成的 EIID 合并到本虚拟机的待处理位图，客户机写门铃也经过同一位图。客户机对 4 KiB 门铃页的访问必须为自然对齐的 32 位读写。读取返回零，偏移量 `0` 和 `4` 的写入分别按小端和大端解析，其他位置的写入忽略。宿主不向客户机或物理设备开放硬件门铃。运行期先发布状态再唤醒 vCPU，等待条件同时检查软件位图和卸载后保存的 IMSIC 快照。投递开关开启且同一非零 ID 同时处于使能和待处理状态时，若阈值为零或 ID 小于阈值，vCPU 就不能休眠。该判断无需等待 HGEIP 更新。

AxVM 从目标核对应的 S 级 IMSIC 读取 `riscv,num-guest-ids`，仅在该属性缺失时使用 `riscv,num-ids`。K3 的宿主有 511 个中断 ID，客户机只有 63 个。QEMU 用例的客户机有 255 个。客户机容量必须满足 `64 × n − 1`，其中 `n` 为 1 到 4，且容量不得超过宿主。客户机设备树、APLIC 目标和门铃使用同一上限。[K3 板测](../../tests/system/axvisor/board/bananapi-k3/README.md#23-虚拟-aia)通过串口输入验证中断投递。

每个宿主核在启用虚拟化时检查 HGEIE、VGEIN、状态使能权限及 VS 间接寄存器访问，在临时关闭投递时写入并回读文件 1 的 EIE，检验有效位和对应的 EIP 寄存器，随后恢复使能位及投递开关。设备规划要求目标核已启用且实测容量等于固件声明值。即使固件少报，客户机仍可能通过间接 CSR 操作高位寄存器，因此容量不一致时拒绝创建虚拟机。每次绑定独占当前核的第一个 VS 文件，只访问硬件实际提供的 `n` 组使能和待处理寄存器。绑定和卸载时交换投递开关、阈值、使能位和待处理位，交换过程中先关闭投递，最后恢复投递开关。进入 VS 前，vCPU 将排队的 EIID 合入硬件待处理位，客户机通过 `stopei` 自行领取。跨核迁移、直接映射 MSI 门铃和设备 DMA 需要独立的所有权协议，当前路径不开放这些能力。

运行 `cargo xtask axvisor test qemu --arch riscv64 --test-case qemu/riscv64/aia`。在同一台 AIA 宿主上，VM1 使用宿主核 1 和虚拟 PLIC，VM2 使用宿主核 2 和虚拟 APLIC、硬件辅助 IMSIC。VM1 必须检测到 PLIC，VM2 必须检测到 IMSIC 和 APLIC 的 MSI 转发。两台客户机各自清除页缓存并读取 `/dev/vda`，检查唯一的 VirtIO 中断计数是否增加。VM1 写入的磁盘标记在 VM2 上应不可见。兼容性验证使用 `qemu/riscv64/smoke/shell-and-block` 和 `qemu/riscv64/smoke/smp-ipi`。
