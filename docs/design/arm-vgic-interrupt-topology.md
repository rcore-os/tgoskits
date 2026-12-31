# 基于解析后设备图的 AArch64 VGIC 与中断拓扑

状态：PR #1718 的实现基线

## 范围与参考

通用设备图、dyn 模型、资源、claim、runtime 和固件契约见 `axvisor-resolved-device-graph.md`。本文只规定 AArch64 非安全 Group1 客户机需要的 GICv2、GICv3、ITS/LPI、软件中断和预配置物理 SPI 路径。

语义参考 Arm IHI 0048、Arm IHI 0069、Linux v7.1 KVM VGIC 文档和 QEMU 10.1.0。PR #1612 只作为设计和测试参考，不复制其与当前 `dev` 冲突的 machine/provider/SCMI 等实现。

Secure Group0/Group1S、GICv3.1 ESPI、GICv4/vPE、嵌套虚拟化和外部 live-migration 格式不属于本次范围。

## 分层原则

```text
axdevice_base
  类型化中断 ID、IrqLine、控制器能力 trait
        ^
axdevice
  dyn DeviceModel、设备图、资源、claim、bundle、runtime
        ^
AxVM 内部 ARM 架构适配
  host FDT 解析、ArmVgicConfig、固件、vCPU 与物理 IRQ 生命周期
        ^
arm_vgic / ax-cpu / host GIC backend
```

通用层不规定四架构的设备顺序。AArch64 自己完成 host GIC/FDT 解析、VGIC 计划、控制器 bundle 注册、普通设备构建、vCPU binding、物理 SPI backing、地址空间和 vCPU setup。RISC-V、x86 与 LoongArch 保留各自完全不同的顺序。

资源、固件身份、VGIC 配置和可变运行时状态按变化原因拆分，不建立同时持有所有内容的巨型 `VmPlan`。AArch64 计划由 `VmDevicePlan`、VGIC construction plan 和 firmware plan 等小组件组合。

## 状态所有权

每个 VM 只有一个 `Arc<VgicCore>`。enable、pending latch、当前 line level、active、priority、group、trigger、target/route 和 backing 都只保存在该 core 中。GICD、GICC/GICR、ICC 和 ITS 前端只负责架构访问解码，不保存第二份状态，也不向 host GICD/GICR 透传客户机写入。

GICv2 与 GICv3 只表示 guest 可见的硬件协议和 MMIO 拓扑，不形成两套内部状态模型。`ArmVgicConfig` 在构造时一次性选择 banked distributor + GICC，或 shared/affinity distributor + GICR/ICC/ITS；构造后的设备不保存 distributor 版本字段，也不在访问热路径动态查询版本。两类前端最终读写同一个 `VgicCore` canonical state。

同一个 `Arc<VgicCore>` 同时以具体类型服务 vCPU、EOI 和物理 backing，并转换为 `Arc<dyn VirtualInterruptController>` 注册给设备框架。这里没有转发状态机和 `InterruptFabric`。

`WiredIrqInput` 只表达电气 source 聚合：edge 调用 `pulse()`；level 调用 `assert()/deassert()`；shared-level 使用 wired-OR；source drop 自动撤销断言。LR 只是规范状态的有限硬件缓存，满时保留在软件 overflow 队列，不 panic。

### MMIO 访问者身份

触发 MMIO exit 的 VM-local vCPU 是访问者身份的唯一所有者。各架构 exit handler 在仍持有实际 `AxVCpuRef` 时取得 `vcpu.id()`，转换为类型化 `DeviceVcpuId`，再经共享 MMIO handler、`DeviceRuntime` 和一次访问生命周期内的 `DeviceAccess` 传到设备。该身份描述 guest architectural accessor，与承载回调的 host CPU、任务或 TLS 无关；调度、抢占或 host CPU 迁移不能改变它。

数据流固定为：

```text
architecture VM exit -> DeviceVcpuId -> DeviceRuntime
  -> DeviceAccess -> Device::read/write -> VGIC banked register
```

GICv2 CPU interface 以及 distributor 中的 SGI/PPI banked 寄存器必须读取 `DeviceAccess::source_vcpu()`。所有 guest MMIO、PIO 和 SysReg 请求都必须在构造时给出 source，不存在可选 identity 或无身份 guest helper。management/debug 操作应使用专门的 typed service，不能伪装为 guest access。GICv3 distributor 的共享寄存器和由 MMIO 地址直接选择 frame 的 redistributor 不依赖当前访问者。

`DeviceAccess` 只保存本次 transaction 的 source vCPU、bus、address 与 width；`DeviceContext` 只保存 DMA、timer、wake、VM control 等运行能力。IRQ target vCPU 仍由 VGIC 路由状态决定，不能用 access source 代替。例如 source vCPU 0 可以配置并触发 target vCPU 1 的 SPI。

不采用以下替代方案：

- host TLS/current-vCPU 查询：身份会被执行位置隐式决定，无法承受迁移、嵌套回调或异步处理；
- VM-global 可变 current-vCPU slot：并发 vCPU exit 会互相覆盖，且需要额外锁和回滚；
- 各设备单独传递裸 `usize`：会绕过统一 dispatch boundary，无法由类型系统保证 identity 完整性。

本改动不引入新的 vCPU 生命周期、task binding、异步 MMIO completion 或 GIC 状态模型，也不改变无需 per-vCPU bank 的设备访问语义。

## 配置与不可变计划

AArch64 在最终客户机 FDT 生成前完成两阶段计划：

1. 解析 host GIC、ITS、串口、timer、vCPU affinity 和物理 IRQ，净化为拥有所有权的 machine/firmware profile；
2. 创建 `ArmVgicConfig`、设备图和资源计划，之后禁止重新探测、重新分配或从 guest DT 反向恢复配置。

`ArmVgicConfig::{V2,V3}` 包含 GICD/GICC 或 GICD/GICR region、全部 GICR region、stride、vCPU affinity、SPI/LPI 容量、LR/priority 能力、ITS 和固定 `AssignedSpiConfig`。host 与 guest GIC 版本必须一致，跨版本直接拒绝。

GICv2 最多支持 8 个 vCPU。GICv3 校验 MPIDR affinity 唯一性、GICR frame 容量、region 不重叠和 stride。host 没有可用 ITS 时，配置不包含 ITS，固件不生成 ITS，任何 MSI 需求明确失败。

## VGIC 作为 dyn host replacement

设备图中的 VGIC 节点是 `HostReplacement`，保存同一个 VGIC model 实例。`requirements()` 为 distributor、每段 CPU-interface/redistributor region 和每个 ITS 声明命名 fixed MMIO slot；`build()` 逐项消费并校验解析后的范围，然后创建 VGIC frontends、系统寄存器适配器和 `ControllerRegistration`。

host replacement 沿用 host 固件地址、GICR/ITS 布局和中断身份，客户机只修改虚拟状态。所有 VGIC MMIO 仍由 stage-2 捕获，不直接映射 host 寄存器。普通虚拟设备只依赖 dyn controller，通过自动分配或平台 fixed slot 获得中断线。

注册顺序为：

1. 创建并注册 VGIC bundle；
2. 构建普通 IRQ/MSI 设备；
3. 为每个 vCPU 建立类型化 VGIC binding；
4. 建立物理 SPI backing；
5. 映射地址空间并完成 vCPU setup。

不允许遍历设备并 downcast 某个 GIC frontend 补配置。

## 资源命名空间与 claim

MMIO、PIO、`(controller,input)`、host IRQ、按 ITS 隔离的 DeviceID/EventID 和 controller-global LPI 是不同命名空间。AArch64 resource pool 提供自动 MMIO 和可分配 SPI；VGIC 内部范围、timer PPI、host replacement 和物理 SPI 在自动分配前保留。

fixed 请求先占用，auto 请求按节点 ID、种类和 slot 稳定排序并 lowest-first 分配。冲突检查发生在原子 reserve/claim，不执行 `is_free()` 后再占用。错误包含资源域、值、已有所有者和请求者。

claim 只能从 `planned` 进入 `issued` 再进入 `leased`。构建失败、未消费或 bundle 注册失败会回滚；重新构建得到相同最低资源。endpoint registration 与 lease 一同进入 bundle，并与 VGIC controller 索引原子提交。

不采用 `vm-allocator`，因为这里还需要 owner 诊断、跨 controller 域、共享 IRQ 兼容、MSI/LPI 复合占用和 VM 事务语义。私有 lowest-first 搜索以后可以独立替换。

## GICv2/GICv3 主路径

主线 `VgicCore` 继续负责常规非安全客户机路径：

- v2：GICD、GICC、SGI source、PPI、SPI、CPU target、priority、pending/active、EOI/DIR；
- v3：GICD、每 vCPU GICR、ICC 系统寄存器、affinity routing、SGI/PPI/SPI；
- ITS/LPI：host 能力存在时使用同一 VM-local core 与检查过的 guest memory。

保留位和不支持的安全扩展按架构 RAZ/WI，不使用 `todo!`、panic 或 host register passthrough。每个 INTID 明确区分 pending latch 与仍有效的 line level。

vCPU 路径为：

```text
fold 已保存 LR -> refill -> restore -> guest run -> save -> fold
```

pause/resume 保存 HCR、VMCR、APR 和使用中的 LR。主线虚拟 timer、maintenance、EOI/DIR 和 LR overflow 实现保持权威，不在本分支复制另一套状态机。

`arm_vgic::CpuInterfaceState` 持有每个 vCPU 的长期状态。进入和退出客户机时，`VcpuInterruptBinding` 只复制 `CpuInterfaceCore`，通过 `CpuInterfaceSnapshot` 传递 HCR、VMCR、APR、最多 16 个 LR 及 GICv2 配置。GICv2 的活动优先级栈和待撤回标记始终留在原状态内。实现 `GicV3Backend` 的外部后端需将原来的 `load_cpu_interface`、`save_cpu_interface` 迁移到 `load_cpu_interface_snapshot`、`save_cpu_interface_snapshot`。保存时在传入的快照中更新硬件观察值，须保持 LR 数量及同一中断的来源一致。

`VcpuDelivery::refill_snapshot()` 先处理队列和维护中断，再生成快照。`list_register_count` 指定配置的槽位数，`used_list_registers()` 给出最后一个已占用槽位之后的上界，允许中间有空槽。硬件运行期间仍可能发生电平降低、清除 pending 或调整路由。保存后，`merge_snapshot()` 在 vCPU 锁内按最新撤回标记移除 pending，保留已发生的激活。它先检查整组 LR 的来源，再写回快照并对所有驻留中断调用 `fold_resident()`。即使 LR 的位值未变，也要按最新使能状态、路由和优先级决定保留或重新投递。

装载失败时，后端复位与软件回滚都成功才允许重试。保存失败或合并失败时，接口进入 `Faulted`，禁止再次进入客户机。需要回收的中断由 `save_inner()` 在锁外处理，正常回收期间处于 `Retiring`，成功后回到 `Idle`。回调失败时保留未完成的 `RetirementBatch` 并进入 `Faulted`。该机制隔离失败的接口，不保证回滚已执行的外部回调。

硬件寄存器访问只在 AxVM 的 AArch64 `cpu_interface` 适配器内。`HostCpuInterface::V3` 在发现阶段缓存 LR/APR 数量、优先级宽度和 TDIR 能力；每个 host CPU 启用虚拟化时，`gic::enable_current_cpu()` 先核对该 CPU 的能力与基线一致，再调用 `initialize_current_cpu()` 清空 GICv3 的全部 LR，最后启用 maintenance PPI。之后每次成功保存都会清空本次用过的 LR。`load_v3()` 先验证并编码全部 LR，再只写实际使用上界内的槽位。`save_v3()` 每次读取 `ICH_ELRSR_EL2`，即使软件使用上界为零也检查硬件是否仍有活跃 LR；已空 LR 不逐项读取，上界外的活跃 LR 会被清理并报错。保存前置校验失败也清空硬件上下文。这样空闲 vCPU 不逐项访问 LR，且错误路径不会把残留 LR 交给下一个客户机。对应的 KVM 基线是 Linux v7.1 提交 `8cd9520d35a6c38db6567e97dd93b1f11f185dc6` 的 `__vgic_v3_init_lrs()`、`__vgic_v3_save_state()` 和 `__vgic_v3_restore_state()`。GICv2 的 GICH 寄存器协议继续由同一适配器的 v2 分支处理。

`ICH_HCR_EL2.TDIR` 的选择仍受中断生命周期约束：pending LR 可在客户机运行期间变成 active，客户机随后写入 `ICC_DIR_EL1` 时需要由 VGIC 回收软件或物理 backing。仅凭进入时没有 active LR 就关闭 trap 会漏掉这次转换。GICv4 vPE 和物理 MSI 直通需要独立的 host ITS/vPE 能力及资源所有权契约，不由 LR 快照优化隐式启用。

## 物理 SPI

物理 SPI 在计划阶段固定，强制 `guest INTID == host INTID`。host IRQ identity、物理 trigger 和 route 对客户机不可修改。host acknowledge 后进入同一 VGIC 状态，只有客户机 EOI/DIR 后才执行正确的 host deactivate。

host route 使用 AArch64 平台现有 route slot 和 VM 生命周期状态，不增加第二个通用 host IRQ registry。重复物理 SPI 在 VM 可运行前失败。停止、quiesce、drain、deactivate 和销毁沿用主线生命周期。

## FDT

VGIC runtime 与 FDT 使用同一个不可变 profile/config：

- v2 保留 host GICD/GICC 地址，删除 GICH/GICV、maintenance、安全和 host-only 属性；
- v3 保留 host GICD、全部 GICR region、stride 与 cell 描述；
- ITS 只在 host 能力存在时生成；
- phandle 保持或一致重写；
- host replacement 与物理 SPI 保持地址和 INTID 身份。

普通设备固件模型读取解析后的 MMIO/IRQ/MSI slot，不重新分配。固件中出现的每个数字必须能回溯到 `ResolvedDeviceGraph` 或不可变架构计划。

## 锁顺序与锁外动作

锁顺序为：

```text
resource claim -> device/controller registry -> VGIC state -> backend LR/route state
```

持有 VGIC 状态锁时只更新规范状态并产生待执行动作。唤醒、IPI、maintenance 通知、host acknowledge/deactivate 和物理 route 操作都在锁外执行。资源/registry 锁不能在 VGIC 锁内获取。

## 失败与验证矩阵

规划和注册都是全成或全退。VGIC 构建失败释放 endpoint 与 lease；物理 backing 失败先撤销 host route，再销毁注册。固件序列化只读取不可变资源，因此不能描述与 runtime 不同的地址、IRQ、GICR 或 ITS。

| 区域 | 必要证据 |
| --- | --- |
| planner | fixed 优先、输入顺序无关、lowest-first、溢出/耗尽、失败后最低资源重试 |
| namespace | 跨 controller 同号、exclusive 冲突、shared trigger 不匹配、ITS 隔离、全局 LPI |
| claim/runtime | 重复/未消费、bundle 回滚、controller 缺失/重复/ID 不匹配、seal |
| VGIC | SGI/PPI/SPI、line/latch、pending/active、priority/route、overflow、maintenance、EOI/DIR、显式 MMIO vCPU identity、GICv2 banked 隔离和缺失 identity 拒绝 |
| firmware | VGIC config、设备资源、GIC/ITS/interrupts 来自同一计划 |
| physical | 固定 identity/trigger/route、重复 host SPI、quiesce/drain、EOI/DIR 到 deactivate |
| system | QEMU GICv2 2-vCPU、GICv3+ITS 4-vCPU timer stress 和四架构 smoke |
